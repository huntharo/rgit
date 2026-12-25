//! PWR-459 differential parity with black-box C Git: the long status format
//! and status pathspecs, `merge.conflictStyle` across history commands,
//! combined conflict and merge diffs, `format-patch` series options, and
//! `am` options including the three-way fallback on both reference backends.
//! Every case runs for SHA-1 and SHA-256 and, where references change, for
//! files and reftable. Failpoint cuts cover the three-way stop publication.

#[allow(unused_imports)]
use crate::support;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use support::{Result, git, git_command};

const HASHES: [&str; 2] = ["sha1", "sha256"];
const BACKENDS: [&str; 2] = ["files", "reftable"];
const STYLES: [&str; 3] = ["merge", "diff3", "zdiff3"];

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

/// Run a read-only command with both tools in the same directory and
/// require identical exit codes and standard output.
fn same(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let expected = run(Tool::Git, dir, args)?;
    let actual = run(Tool::Rgit, dir, args)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?} in {}: git stderr {} rgit stderr {}",
        dir.display(),
        text(&expected.stderr),
        text(&actual.stderr)
    );
    assert_eq!(
        text(&actual.stdout),
        text(&expected.stdout),
        "{args:?} in {}",
        dir.display()
    );
    Ok(expected.stdout)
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

/// Observable repository state compared between twin repositories.
fn state(root: &Path, files: &[&str]) -> Result<String> {
    let mut out = String::new();
    out.push_str(&text(&ok(
        Tool::Git,
        root,
        &["log", "--format=%an|%ae|%s|%b|%T|%P", "-6"],
    )?));
    out.push_str(&text(&ok(Tool::Git, root, &["ls-files", "-s"])?));
    out.push_str(&text(&ok(
        Tool::Git,
        root,
        &["status", "--porcelain=v1", "--untracked-files=no"],
    )?));
    for file in files {
        match fs::read(root.join(file)) {
            Ok(bytes) => out.push_str(&format!("{file}: {bytes:?}\n")),
            Err(_) => out.push_str(&format!("{file}: absent\n")),
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Long status format and pathspecs

fn status_variants(dir: &Path, pathspecs: &[&[&str]]) -> Result {
    for format in [
        &["status"][..],
        &["status", "--long"],
        &["status", "-s"],
        &["status", "-sb"],
        &["status", "--porcelain"],
        &["status", "--porcelain=v2", "--branch"],
        &["status", "-uno"],
        &["-c", "advice.statusHints=false", "status"],
    ] {
        same(dir, format)?;
        for pathspec in pathspecs {
            let mut args = format.to_vec();
            args.push("--");
            args.extend_from_slice(pathspec);
            same(dir, &args)?;
        }
    }
    Ok(())
}

#[test]
fn long_status_and_pathspecs_match_git_across_states() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            if !init(root, hash, backend)? {
                continue;
            }
            // Unborn branch: empty, untracked, then staged.
            same(root, &["status"])?;
            write(root, "a.txt", b"a\n")?;
            same(root, &["status"])?;
            same(root, &["status", "-uno"])?;
            ok(Tool::Git, root, &["add", "a.txt"])?;
            same(root, &["status"])?;
            ok(Tool::Git, root, &["commit", "-q", "-m", "a"])?;
            write(root, "f", b"1\n2\n3\n")?;
            write(root, "g", b"g\n")?;
            write(root, "h", b"h\n")?;
            write(root, "dir/sub/x", b"x\n")?;
            write(root, "sp ace", b"space\n")?;
            write(root, "uni\u{e9}", b"unicode\n")?;
            commit_all(root, "base")?;
            same(root, &["status"])?;
            same(root, &["status", "--ignored"])?;
            // Every change kind, untracked directories and ignored files.
            write(root, "f", b"1\n2\n3\n4\n")?;
            ok(Tool::Git, root, &["add", "f"])?;
            write(root, "g", b"changed\n")?;
            fs::remove_file(root.join("h"))?;
            ok(Tool::Git, root, &["mv", "sp ace", "moved space"])?;
            write(root, "new/deep/file", b"untracked\n")?;
            write(root, "new/other", b"untracked\n")?;
            write(root, "top.c", b"untracked\n")?;
            write(root, ".gitignore", b"*.log\n")?;
            write(root, "noise.log", b"ignored\n")?;
            let pathspecs: [&[&str]; 10] = [
                &["f"],
                &["g", "h"],
                &["new"],
                &["new/deep"],
                &["new/deep/file"],
                &["new/*"],
                &["*.c"],
                &["dir"],
                &[":(exclude)new"],
                &["no-such-path"],
            ];
            status_variants(root, &pathspecs)?;
            same(root, &["status", "--ignored"])?;
            same(root, &["status", "--ignored", "-s"])?;
            same(root, &["status", "-uall"])?;
            same(root, &["status", "--no-renames"])?;
            let sub = root.join("dir");
            same(&sub, &["status"])?;
            same(&sub, &["status", "-s"])?;
            same(&sub, &["status", "--", "."])?;
            same(&sub, &["status", "-s", "--", "../g"])?;
            same(&sub, &["status", "--porcelain", "--", "../new"])?;
            same(&sub, &["-c", "status.relativePaths=false", "status"])?;
            // Committable with untracked files hidden.
            same(root, &["status", "-uno"])?;
            ok(Tool::Git, root, &["reset", "-q", "--hard"])?;
            ok(Tool::Git, root, &["clean", "-q", "-fdx"])?;

            // Upstream tracking states.
            let head = text(&ok(Tool::Git, root, &["rev-parse", "HEAD"])?)
                .trim()
                .to_owned();
            ok(Tool::Git, root, &["config", "remote.origin.url", "."])?;
            ok(
                Tool::Git,
                root,
                &[
                    "config",
                    "remote.origin.fetch",
                    "+refs/heads/*:refs/remotes/origin/*",
                ],
            )?;
            ok(Tool::Git, root, &["config", "branch.main.remote", "origin"])?;
            ok(
                Tool::Git,
                root,
                &["config", "branch.main.merge", "refs/heads/main"],
            )?;
            ok(
                Tool::Git,
                root,
                &["update-ref", "refs/remotes/origin/main", &head],
            )?;
            same(root, &["status"])?;
            write(root, "ahead", b"1\n")?;
            commit_all(root, "ahead one")?;
            for args in [
                &["status"][..],
                &["status", "--no-ahead-behind"],
                &["status", "-sb", "--no-ahead-behind"],
                &["status", "--porcelain=v2", "-b", "--no-ahead-behind"],
                &["-c", "status.aheadBehind=false", "status"],
            ] {
                same(root, args)?;
            }
            ok(Tool::Git, root, &["reset", "-q", "--hard", &head])?;
            write(root, "behind", b"1\n")?;
            commit_all(root, "behind one")?;
            write(root, "behind", b"2\n")?;
            commit_all(root, "behind two")?;
            let tip = text(&ok(Tool::Git, root, &["rev-parse", "HEAD"])?)
                .trim()
                .to_owned();
            ok(
                Tool::Git,
                root,
                &["update-ref", "refs/remotes/origin/main", &tip],
            )?;
            ok(Tool::Git, root, &["reset", "-q", "--hard", &head])?;
            same(root, &["status"])?;
            write(root, "diverged", b"1\n")?;
            commit_all(root, "diverged")?;
            same(root, &["status"])?;
            same(root, &["status", "-sb"])?;
            ok(
                Tool::Git,
                root,
                &["config", "branch.main.merge", "refs/heads/gone"],
            )?;
            same(root, &["status"])?;
            same(root, &["status", "-sb"])?;
            ok(Tool::Git, root, &["config", "--unset", "branch.main.merge"])?;

            // Stash summary.
            write(root, "f", b"stashed\n")?;
            ok(Tool::Git, root, &["stash", "-q"])?;
            same(root, &["status", "--show-stash"])?;
            same(root, &["-c", "status.showStash=true", "status"])?;
            ok(Tool::Git, root, &["stash", "drop", "-q"])?;

            // Detached HEAD at and from a checkout.
            ok(Tool::Git, root, &["checkout", "-q", "HEAD~1"])?;
            same(root, &["status"])?;
            same(root, &["status", "-sb"])?;
            write(root, "detached", b"1\n")?;
            commit_all(root, "detached work")?;
            same(root, &["status"])?;
            ok(Tool::Git, root, &["tag", "point", "main"])?;
            ok(Tool::Git, root, &["checkout", "-q", "point"])?;
            same(root, &["status"])?;
            ok(Tool::Git, root, &["checkout", "-q", "main"])?;

            // In-progress operations created by C Git.
            write(root, "f", b"1\nmain\n3\n")?;
            commit_all(root, "main side")?;
            ok(
                Tool::Git,
                root,
                &["checkout", "-q", "-b", "topic", "HEAD~1"],
            )?;
            write(root, "f", b"1\ntopic\n3\n")?;
            write(root, "topic-only", b"t\n")?;
            commit_all(root, "topic side")?;
            write(root, "f", b"1\ntopic two\n3\n")?;
            commit_all(root, "topic second")?;
            ok(Tool::Git, root, &["checkout", "-q", "main"])?;
            let _ = run(Tool::Git, root, &["merge", "topic"])?;
            status_variants(root, &[&["f"], &["topic-only"], &["g"]])?;
            ok(Tool::Git, root, &["add", "f"])?;
            same(root, &["status"])?;
            same(root, &["status", "--", "g"])?;
            ok(Tool::Git, root, &["merge", "--abort"])?;
            let _ = run(Tool::Git, root, &["cherry-pick", "topic~1"])?;
            same(root, &["status"])?;
            ok(Tool::Git, root, &["add", "f"])?;
            same(root, &["status"])?;
            ok(Tool::Git, root, &["cherry-pick", "--abort"])?;
            write(root, "f", b"1\nmain again\n3\n")?;
            commit_all(root, "main again")?;
            let _ = run(Tool::Git, root, &["revert", "--no-edit", "HEAD~1"])?;
            same(root, &["status"])?;
            ok(Tool::Git, root, &["revert", "--abort"])?;
            ok(Tool::Git, root, &["checkout", "-q", "topic"])?;
            let _ = run(Tool::Git, root, &["rebase", "main"])?;
            same(root, &["status"])?;
            ok(Tool::Git, root, &["add", "f"])?;
            same(root, &["status"])?;
            ok(Tool::Git, root, &["rebase", "--abort"])?;
            let edit = command(Tool::Git, root)
                .env("GIT_SEQUENCE_EDITOR", "sed -i.bak -e s/^pick/edit/")
                .args(["rebase", "-i", "HEAD~2"])
                .output()?;
            assert!(edit.status.success(), "{edit:?}");
            same(root, &["status"])?;
            write(root, "topic-only", b"edited\n")?;
            same(root, &["status"])?;
            ok(Tool::Git, root, &["reset", "-q", "HEAD~1"])?;
            same(root, &["status"])?;
            ok(Tool::Git, root, &["checkout", "-q", "--", "."])?;
            ok(Tool::Git, root, &["clean", "-q", "-fd"])?;
            ok(Tool::Git, root, &["rebase", "--abort"])?;
            ok(Tool::Git, root, &["checkout", "-q", "main"])?;
            let mail = ok(
                Tool::Git,
                root,
                &["format-patch", "-1", "--stdout", "topic"],
            )?;
            fs::write(root.join(".git/topic.mbox"), &mail)?;
            let _ = run(Tool::Git, root, &["am", ".git/topic.mbox"])?;
            same(root, &["status"])?;
            ok(Tool::Git, root, &["am", "--abort"])?;
            let _ = run(Tool::Git, root, &["am", "-3", ".git/topic.mbox"])?;
            same(root, &["status"])?;
            ok(Tool::Git, root, &["am", "--abort"])?;
            ok(Tool::Git, root, &["bisect", "start"])?;
            same(root, &["status"])?;
            ok(Tool::Git, root, &["bisect", "reset"])?;
            eprintln!("PASS long status {hash} {backend}");
        }
    }
    Ok(())
}

#[test]
fn long_status_unmerged_kinds_and_hints_match_git() -> Result {
    for hash in HASHES {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        init(root, hash, "files")?;
        write(root, "modify-delete", b"base\n")?;
        write(root, "delete-modify", b"base\n")?;
        write(root, "both", b"base\n")?;
        write(root, "rename", b"r\n")?;
        commit_all(root, "base")?;
        ok(Tool::Git, root, &["checkout", "-q", "-b", "side"])?;
        fs::remove_file(root.join("modify-delete"))?;
        write(root, "delete-modify", b"side\n")?;
        write(root, "both", b"side\n")?;
        write(root, "added", b"side\n")?;
        ok(Tool::Git, root, &["mv", "rename", "side-name"])?;
        commit_all(root, "side")?;
        ok(Tool::Git, root, &["checkout", "-q", "main"])?;
        write(root, "modify-delete", b"main\n")?;
        fs::remove_file(root.join("delete-modify"))?;
        write(root, "both", b"main\n")?;
        write(root, "added", b"main\n")?;
        ok(Tool::Git, root, &["mv", "rename", "main-name"])?;
        commit_all(root, "main")?;
        let _ = run(Tool::Git, root, &["merge", "side"])?;
        status_variants(root, &[&["both"], &["rename"], &["added", "both"]])?;
        same(root, &["status", "--porcelain=v2"])?;
        ok(Tool::Git, root, &["rm", "-q", "modify-delete"])?;
        same(root, &["status"])?;
        ok(Tool::Git, root, &["merge", "--abort"])?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// merge.conflictStyle

/// Build twin repositories with a base, a `side` branch and a diverged
/// `main`, plus a CRLF file that conflicts the same way.
fn conflict_twins(
    hash: &str,
    backend: &str,
    style: &str,
) -> Result<Option<[tempfile::TempDir; 2]>> {
    let twins = [tempfile::tempdir()?, tempfile::tempdir()?];
    for twin in &twins {
        let root = twin.path();
        if !init(root, hash, backend)? {
            return Ok(None);
        }
        git(root, &["config", "merge.conflictStyle", style])?;
        write(root, "f", b"1\n2\n3\n4\n5\n6\n")?;
        write(root, "crlf", b"a\r\nx\r\nb\r\n")?;
        write(root, "clean", b"c1\nc2\nc3\nc4\nc5\nc6\nc7\n")?;
        commit_all(root, "base")?;
        ok(Tool::Git, root, &["checkout", "-q", "-b", "side"])?;
        write(root, "f", b"1\nX\nQ\nY\n5\n6\n")?;
        write(root, "crlf", b"a\r\nT\r\nb\r\n")?;
        write(root, "clean", b"c1\nc2\nc3\nc4\nc5\nc6\nside\n")?;
        commit_all(root, "side change")?;
        ok(Tool::Git, root, &["checkout", "-q", "main"])?;
        write(root, "f", b"1\nX\nQ\nZ\n5\n6\n")?;
        write(root, "crlf", b"a\r\nO\r\nb\r\n")?;
        write(root, "clean", b"main\nc2\nc3\nc4\nc5\nc6\nc7\n")?;
        commit_all(root, "main change")?;
        write(root, "f", b"1\nX\nQ\nW\n5\n6\n")?;
        write(root, "crlf", b"a\r\nP\r\nb\r\n")?;
        commit_all(root, "main follow-up")?;
    }
    Ok(Some(twins))
}

#[test]
fn conflict_styles_match_git_for_history_commands_and_merge_tree() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            for style in STYLES {
                let Some(twins) = conflict_twins(hash, backend, style)? else {
                    continue;
                };
                let [expected, actual] = [twins[0].path(), twins[1].path()];
                let files = ["f", "crlf", "clean"];
                let main = text(&ok(Tool::Git, expected, &["rev-parse", "main"])?)
                    .trim()
                    .to_owned();
                for args in [
                    &["merge", "side"][..],
                    &["cherry-pick", "side"],
                    &["revert", "--no-edit", "HEAD~1"],
                ] {
                    let _ = run(Tool::Git, expected, args)?;
                    let _ = run(Tool::Rgit, actual, args)?;
                    assert_eq!(
                        state(actual, &files)?,
                        state(expected, &files)?,
                        "{hash} {backend} {style} {args:?}"
                    );
                    for (tool, root) in [(Tool::Git, expected), (Tool::Rgit, actual)] {
                        let _ = run(tool, root, &[args[0], "--abort"])?;
                        ok(Tool::Git, root, &["reset", "-q", "--hard", &main])?;
                    }
                }
                for (tool, root) in [(Tool::Git, expected), (Tool::Rgit, actual)] {
                    ok(Tool::Git, root, &["checkout", "-q", "side"])?;
                    let _ = run(tool, root, &["rebase", "main"])?;
                }
                assert_eq!(
                    state(actual, &files)?,
                    state(expected, &files)?,
                    "{hash} {backend} {style} rebase"
                );
                for (tool, root) in [(Tool::Git, expected), (Tool::Rgit, actual)] {
                    let _ = run(tool, root, &["rebase", "--abort"])?;
                    ok(Tool::Git, root, &["checkout", "-q", "-f", "main"])?;
                }
                let tree = same(expected, &["merge-tree", "--write-tree", "main", "side"])?;
                let id = text(&tree).lines().next().unwrap_or_default().to_owned();
                for file in files {
                    same(expected, &["cat-file", "-p", &format!("{id}:{file}")])?;
                }
                eprintln!("PASS conflict style {hash} {backend} {style}");
            }
        }
    }
    Ok(())
}

#[test]
fn unknown_conflict_style_is_refused_before_any_write() -> Result {
    let Some(twins) = conflict_twins("sha1", "files", "merge")? else {
        return Ok(());
    };
    let root = twins[1].path();
    git(root, &["config", "merge.conflictStyle", "bogus"])?;
    let before = state(root, &["f"])?;
    let output = run(Tool::Rgit, root, &["merge", "side"])?;
    assert_eq!(output.status.code(), Some(128), "{output:?}");
    assert!(
        text(&output.stderr).contains("merge.conflictStyle"),
        "{output:?}"
    );
    assert_eq!(state(root, &["f"])?, before);
    assert!(!root.join(".git/MERGE_HEAD").exists());
    Ok(())
}

// ---------------------------------------------------------------------------
// Combined diffs

#[test]
fn combined_diffs_match_git_for_conflicts_and_merge_commits() -> Result {
    for hash in HASHES {
        for style in STYLES {
            let Some(twins) = conflict_twins(hash, "files", style)? else {
                continue;
            };
            let root = twins[0].path();
            let _ = run(Tool::Git, root, &["merge", "side"])?;
            for args in [
                &["diff"][..],
                &["diff", "--cc"],
                &["diff", "-c"],
                &["diff", "-U1"],
                &["diff", "--", "f"],
            ] {
                same(root, args)?;
            }
            // A deleted conflicted worktree file.
            fs::remove_file(root.join("crlf"))?;
            same(root, &["diff"])?;
            // Resolve and commit, then compare combined tree diffs.
            write(root, "f", b"1\nX\nQ\nresolved\n5\n6\n")?;
            write(root, "crlf", b"a\r\nR\r\nb\r\n")?;
            ok(Tool::Git, root, &["add", "f", "crlf"])?;
            ok(Tool::Git, root, &["commit", "-q", "--no-edit"])?;
            for args in [
                &["diff", "HEAD", "HEAD^1", "HEAD^2"][..],
                &["diff", "-c", "HEAD", "HEAD^1", "HEAD^2"],
                &["diff", "--cc", "HEAD", "HEAD^1", "HEAD^2"],
                &["diff", "HEAD^!"],
                &["diff", "HEAD^!", "--", "f"],
            ] {
                same(root, args)?;
            }
        }
        // Modify/delete conflicts have no combined patch.
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        init(root, hash, "files")?;
        write(root, "a", b"1\n2\n")?;
        commit_all(root, "base")?;
        ok(Tool::Git, root, &["checkout", "-q", "-b", "side"])?;
        ok(Tool::Git, root, &["rm", "-q", "a"])?;
        ok(Tool::Git, root, &["commit", "-q", "-m", "delete"])?;
        ok(Tool::Git, root, &["checkout", "-q", "main"])?;
        write(root, "a", b"1\n2\n3\n")?;
        commit_all(root, "modify")?;
        let _ = run(Tool::Git, root, &["merge", "side"])?;
        same(root, &["diff"])?;
        same(root, &["diff", "-c"])?;
    }
    Ok(())
}

/// SplitMix64, so seeded cases are reproducible without dependencies.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

/// Unique lines keep every alignment unambiguous, so the combined format,
/// hunk grouping and the dense filter are compared without depending on how
/// diff engines break ties between repeated lines.
fn mutate(rng: &mut Rng, lines: &mut Vec<String>, counter: &mut usize) {
    for _ in 0..=rng.below(4) {
        let at = rng.below(lines.len() + 1);
        *counter += 1;
        let token = format!("1u{counter}\n");
        match rng.below(3) {
            0 if at < lines.len() => lines[at] = token,
            1 => lines.insert(at, token),
            _ if at < lines.len() => {
                lines.remove(at);
            }
            _ => lines.push(token),
        }
    }
}

#[test]
fn seeded_combined_diffs_match_git_on_unambiguous_inputs() -> Result {
    let mut counter = 0;
    for seed in 0..24u64 {
        let mut rng = Rng(seed);
        let hash = HASHES[rng.below(2)];
        let style = STYLES[rng.below(3)];
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        init(root, hash, "files")?;
        git(root, &["config", "merge.conflictStyle", style])?;
        let base: Vec<String> = (0..3 + rng.below(12)).map(|n| format!("0b{n}\n")).collect();
        write(root, "f", base.concat().as_bytes())?;
        commit_all(root, "base")?;
        ok(Tool::Git, root, &["checkout", "-q", "-b", "side"])?;
        let mut side = base.clone();
        mutate(&mut rng, &mut side, &mut counter);
        write(root, "f", side.concat().as_bytes())?;
        commit_all(root, "side")?;
        ok(Tool::Git, root, &["checkout", "-q", "main"])?;
        let mut main = base.clone();
        mutate(&mut rng, &mut main, &mut counter);
        write(root, "f", main.concat().as_bytes())?;
        commit_all(root, "main")?;
        // diff3 sections repeat base lines, so only the merge style keeps
        // every alignment unambiguous.
        let merged = run(Tool::Git, root, &["merge", "side"])?;
        if style == "merge" {
            same(root, &["diff"])?;
            same(root, &["diff", "-c"])?;
        }
        if !merged.status.success() && style == "merge" {
            let current = fs::read_to_string(root.join("f"))?;
            let mut lines: Vec<String> = current
                .split_inclusive('\n')
                .filter(|line| {
                    !["<<<<<<<", "|||||||", "=======", ">>>>>>>"]
                        .iter()
                        .any(|marker| line.starts_with(marker))
                })
                .map(str::to_owned)
                .collect();
            if rng.below(2) == 0 {
                mutate(&mut rng, &mut lines, &mut counter);
            }
            write(root, "f", lines.concat().as_bytes())?;
            ok(Tool::Git, root, &["add", "f"])?;
            ok(Tool::Git, root, &["commit", "-q", "--no-edit"])?;
            same(root, &["diff", "-c", "HEAD", "HEAD^1", "HEAD^2"])?;
            same(root, &["diff", "HEAD^!"])?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// format-patch

/// Replace values that depend on the wall clock: Message-ID timestamps and
/// the cover letter's current date.
fn normalize_mail(bytes: &[u8]) -> String {
    let mut out = String::new();
    for line in text(bytes).split_inclusive('\n') {
        let mut line = line.to_owned();
        if let Some(start) = line.find(".git.") {
            let head = &line[..start];
            if let Some(dot) = head.rfind('.') {
                line = format!("{}.<time>{}", &head[..dot], &line[start..]);
            }
        }
        out.push_str(&line);
    }
    out
}

#[test]
fn format_patch_series_options_match_git() -> Result {
    for hash in HASHES {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        init(root, hash, "files")?;
        write(root, "f", b"1\n")?;
        commit_all(root, "base")?;
        let base = text(&ok(Tool::Git, root, &["rev-parse", "HEAD"])?)
            .trim()
            .to_owned();
        write(root, "f", b"2\n")?;
        ok(Tool::Git, root, &["add", "f"])?;
        ok(
            Tool::Git,
            root,
            &[
                "commit",
                "-q",
                "-m",
                "two",
                "-m",
                "From the body\n\nSigned-off-by: Test <test@example.invalid>",
            ],
        )?;
        write(root, "new", b"n\n")?;
        ok(Tool::Git, root, &["add", "new"])?;
        let author = command(Tool::Git, root)
            .env("GIT_AUTHOR_NAME", "Ren\u{e9}e Author")
            .args(["commit", "-q", "-m", "R\u{e9}sum\u{e9} three"])
            .output()?;
        assert!(author.status.success(), "{author:?}");
        write(root, "f", b"4\n")?;
        commit_all(
            root,
            "a subject that is long enough to wrap in the cover letter shortlog section",
        )?;
        let signature = "--signature=SIG";
        let cases: Vec<Vec<String>> = [
            "-1",
            "-3",
            "-3 --cover-letter",
            "-2 -v2 --subject-prefix=RFC -s --zero-commit",
            "-3 --thread",
            "-3 --thread --in-reply-to=x@y",
            "-3 --thread=deep --cover-letter",
            "-3 --thread=deep --in-reply-to=<z@y>",
            "-3 --thread --cover-letter --in-reply-to=x@y",
            "-2 --in-reply-to=a@b",
            "-1 --no-stat",
            "-2 --no-stat -s",
            "-2 -N",
            "-1 -n",
            "--rfc -1",
            "-3 --cover-letter --base=BASE",
            "-2 --base=BASE",
            "-3 --cover-letter -v4 --thread --in-reply-to=r@s -s --zero-commit --no-stat",
            "--no-signature -2",
            "BASE..HEAD",
        ]
        .iter()
        .map(|case| {
            case.replace("BASE", &base)
                .split(' ')
                .map(str::to_owned)
                .collect()
        })
        .collect();
        for case in &cases {
            let mut args = vec!["format-patch", "--stdout", signature];
            args.extend(case.iter().map(String::as_str));
            let expected = ok(Tool::Git, root, &args)?;
            let actual = ok(Tool::Rgit, root, &args)?;
            assert_eq!(
                normalize_mail(&actual),
                normalize_mail(&expected),
                "{hash} {args:?}"
            );
        }
        // Output directory names and listing.
        for (tool, directory) in [(Tool::Git, "out-git"), (Tool::Rgit, "out-rgit")] {
            let listing = ok(
                tool,
                root,
                &[
                    "format-patch",
                    signature,
                    "-o",
                    directory,
                    "-v3",
                    "--cover-letter",
                    "-3",
                ],
            )?;
            let names: Vec<String> = text(&listing)
                .lines()
                .map(|line| line.replace(directory, "OUT"))
                .collect();
            assert_eq!(names.len(), 4, "{tool:?} {names:?}");
            assert!(
                names[0].ends_with("v3-0000-cover-letter.patch"),
                "{names:?}"
            );
        }
        for entry in fs::read_dir(root.join("out-git"))? {
            let entry = entry?;
            let ours = fs::read(root.join("out-rgit").join(entry.file_name()))?;
            assert_eq!(
                normalize_mail(&ours),
                normalize_mail(&fs::read(entry.path())?),
                "{hash} {:?}",
                entry.file_name()
            );
        }
        // Legacy rgit count spelling still selects the last commit.
        let legacy = ok(Tool::Rgit, root, &["format-patch", "--stdout", "-n", "1"])?;
        let modern = ok(Tool::Rgit, root, &["format-patch", "--stdout", "-1"])?;
        assert_eq!(normalize_mail(&legacy), normalize_mail(&modern));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// am

/// Twin repositories and a mailbox of four patches: a conflicting edit, a
/// CRLF edit, an empty commit and a scissors message with in-body headers.
fn am_twins(hash: &str, backend: &str, style: &str) -> Result<Option<[tempfile::TempDir; 2]>> {
    let twins = [tempfile::tempdir()?, tempfile::tempdir()?];
    for twin in &twins {
        let root = twin.path();
        if !init(root, hash, backend)? {
            return Ok(None);
        }
        git(root, &["config", "merge.conflictStyle", style])?;
        write(root, "f", b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n")?;
        write(root, "crlf", b"a\r\nb\r\nc\r\n")?;
        write(root, "g", b"g1\ng2\ng3\ng4\ng5\ng6\ng7\ng8\n")?;
        commit_all(root, "init")?;
        ok(Tool::Git, root, &["checkout", "-q", "-b", "side"])?;
        write(root, "f", b"1\nX\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n")?;
        ok(Tool::Git, root, &["add", "f"])?;
        ok(
            Tool::Git,
            root,
            &["commit", "-q", "-m", "side change", "-m", "body"],
        )?;
        write(root, "crlf", b"a\r\nB\r\nc\r\n")?;
        commit_all(root, "crlf change")?;
        ok(
            Tool::Git,
            root,
            &["commit", "-q", "--allow-empty", "-m", "empty one"],
        )?;
        write(root, "g", b"g1\ng2\ng3\ng4\ng5\ng6\ng7\nEND\n")?;
        commit_all(root, "edit end")?;
        let mail = ok(
            Tool::Git,
            root,
            &["format-patch", "--always", "--stdout", "-4"],
        )?;
        let mail = text(&mail).replacen(
            "Subject: [PATCH 4/4] edit end\n",
            "Subject: [PATCH 4/4] edit end\nMessage-ID: <id4@example.invalid>\n",
            1,
        );
        let mail = match mail.rfind("\n---\n") {
            Some(at) => format!(
                "{}\n\nlead text\n-- >8 --\nSubject: cut subject\nFrom: Other <other@example.invalid>\n\ncut body{}",
                &mail[..at],
                &mail[at..]
            ),
            None => mail,
        };
        fs::write(root.join(".git/series.mbox"), mail)?;
        ok(Tool::Git, root, &["checkout", "-q", "main"])?;
        write(root, "f", b"1\nZ\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n")?;
        write(root, "g", b"S\ng1\ng2\ng3\ng4\ng5\ng6\ng7\ng8\n")?;
        commit_all(root, "main change")?;
    }
    Ok(Some(twins))
}

/// Drive `am` to completion the same way for both tools: resolve content
/// conflicts by writing `resolved`, skip any other stop.
fn drive_am(tool: Tool, root: &Path, args: &[&str]) -> Result<String> {
    let mut log = String::new();
    let mut command_args = vec!["am"];
    command_args.extend_from_slice(args);
    command_args.push(".git/series.mbox");
    let first = run(tool, root, &command_args)?;
    log.push_str(&format!("start {:?}\n", first.status.code()));
    for _ in 0..6 {
        if !root.join(".git/rebase-apply").exists() {
            break;
        }
        let status = text(&ok(Tool::Git, root, &["status", "--porcelain"])?);
        log.push_str(&format!("stop {status:?}\n"));
        log.push_str(&state(root, &["f", "crlf", "g"])?);
        if status.lines().any(|line| line.starts_with("UU")) {
            write(root, "f", b"resolved\n")?;
            ok(tool, root, &["add", "f"])?;
            let next = run(tool, root, &["am", "--continue"])?;
            log.push_str(&format!("continue {:?}\n", next.status.code()));
        } else {
            let next = run(tool, root, &["am", "--skip"])?;
            log.push_str(&format!("skip {:?}\n", next.status.code()));
        }
    }
    log.push_str(&state(root, &["f", "crlf", "g"])?);
    Ok(log)
}

#[test]
fn am_options_and_three_way_match_git_on_both_backends() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            for (style, args) in [
                ("merge", &["-3"][..]),
                ("diff3", &["-3"]),
                ("zdiff3", &["--3way"]),
                ("merge", &[]),
                ("merge", &["-3", "--keep-cr"]),
                ("merge", &["--keep-cr", "--empty=drop"]),
                ("merge", &["-3", "--empty=keep", "-s", "-m"]),
                ("merge", &["-3", "--scissors", "--message-id", "--signoff"]),
                ("merge", &["-3", "-c", "--empty=drop"]),
            ] {
                let Some(twins) = am_twins(hash, backend, style)? else {
                    continue;
                };
                let expected = drive_am(Tool::Git, twins[0].path(), args)?;
                let actual = drive_am(Tool::Rgit, twins[1].path(), args)?;
                assert_eq!(actual, expected, "{hash} {backend} {style} {args:?}");
                git(twins[1].path(), &["fsck", "--strict"])?;
            }
            eprintln!("PASS am options {hash} {backend}");
        }
    }
    Ok(())
}

// upstream=t4151
#[test]
fn am_three_way_abort_restores_the_original_branch() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let Some(twins) = am_twins(hash, backend, "diff3")? else {
                continue;
            };
            let root = twins[1].path();
            let before = state(root, &["f", "crlf", "g"])?;
            let output = run(Tool::Rgit, root, &["am", "-3", ".git/series.mbox"])?;
            assert_eq!(output.status.code(), Some(128), "{output:?}");
            assert!(text(&output.stderr).contains("Merge conflict in f"));
            same(root, &["status"])?;
            ok(Tool::Rgit, root, &["am", "--abort"])?;
            assert_eq!(
                state(root, &["f", "crlf", "g"])?,
                before,
                "{hash} {backend}"
            );
            assert!(!root.join(".git/rebase-apply").exists());
        }
    }
    Ok(())
}

#[test]
fn am_three_way_recovers_from_every_publication_cut() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            for cut in [
                "am.three-way-stopped",
                "apply.journal-published",
                "checkout.after-leaf",
                "apply.index-published",
                "am.three-way-published",
                "update-ref.prepared",
            ] {
                let Some(twins) = am_twins(hash, backend, "merge")? else {
                    continue;
                };
                let [reference, root] = [twins[0].path(), twins[1].path()];
                drive_am(Tool::Rgit, reference, &["-3"])?;
                let expected = state(reference, &["f", "crlf", "g"])?;
                let failed = command(Tool::Rgit, root)
                    .env("RGIT_FAILPOINT", format!("{cut}:error"))
                    .args(["am", "-3", ".git/series.mbox"])
                    .output()?;
                assert_eq!(failed.status.code(), Some(128), "{cut}: {failed:?}");
                assert!(
                    root.join(".git/rebase-apply/rgit-state").is_file(),
                    "{hash} {backend} {cut}"
                );
                // An interrupted publication completes before the session
                // continues; the stop is then the published conflict.
                let resumed = run(Tool::Rgit, root, &["am", "--continue"])?;
                assert_eq!(resumed.status.code(), Some(128), "{cut}: {resumed:?}");
                assert!(!root.join(".git/rgit-apply").exists(), "{cut}");
                let status = text(&ok(Tool::Git, root, &["status", "--porcelain"])?);
                assert!(status.contains("UU f"), "{hash} {backend} {cut}: {status}");
                write(root, "f", b"resolved\n")?;
                ok(Tool::Rgit, root, &["add", "f"])?;
                let _ = run(Tool::Rgit, root, &["am", "--continue"])?;
                for _ in 0..6 {
                    if !root.join(".git/rebase-apply").exists() {
                        break;
                    }
                    let _ = run(Tool::Rgit, root, &["am", "--skip"])?;
                }
                assert_eq!(
                    state(root, &["f", "crlf", "g"])?,
                    expected,
                    "{hash} {backend} {cut}"
                );
                git(root, &["fsck", "--strict"])?;
            }
            eprintln!("PASS am three-way cuts {hash} {backend}");
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_am_three_way_refuses_stale_mapped_preimages() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for hash in HASHES {
        for backend in BACKENDS {
            for phase in ["live", "final-unmap"] {
                let fixture = tempfile::tempdir()?;
                let root = fixture.path();
                if !init(root, hash, backend)? {
                    continue;
                }
                let old_bytes = vec![b'A'; 8192];
                write(root, "mapped", &old_bytes)?;
                write(root, "f", b"1\n2\n3\n")?;
                commit_all(root, "base")?;
                let head = text(&ok(Tool::Git, root, &["rev-parse", "HEAD"])?)
                    .trim()
                    .to_owned();
                ok(Tool::Git, root, &["checkout", "-q", "-b", "side"])?;
                write(root, "f", b"1\nside\n3\n")?;
                commit_all(root, "side")?;
                fs::write(
                    root.join(".git/input.mbox"),
                    ok(Tool::Git, root, &["format-patch", "-1", "--stdout"])?,
                )?;
                ok(Tool::Git, root, &["checkout", "-q", "main"])?;
                write(root, "f", b"1\nmain\n3\n")?;
                commit_all(root, "main")?;
                let main = text(&ok(Tool::Git, root, &["rev-parse", "HEAD"])?)
                    .trim()
                    .to_owned();
                assert_ne!(main, head);
                let index = fs::read(root.join(".git/index"))?;
                let output = Command::new("python3")
                    .arg(&helper)
                    .arg(root)
                    .arg(phase)
                    .arg("::command::")
                    .arg(env!("CARGO_BIN_EXE_rgit"))
                    .arg("-C")
                    .arg(root)
                    .args(["am", "-3", ".git/input.mbox"])
                    .output()?;
                assert!(output.status.success(), "{output:?}");
                let evidence = text(&output.stdout);
                if evidence.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                    eprintln!("{evidence}");
                    continue;
                }
                assert!(evidence.contains("STATUS PASS APFS"), "{evidence}");
                assert_eq!(
                    evidence
                        .lines()
                        .filter(|line| line.starts_with("RESULT 128 "))
                        .count(),
                    1,
                    "{evidence}"
                );
                assert_eq!(
                    fs::read(root.join("mapped"))?,
                    old_bytes.iter().map(|byte| byte ^ 1).collect::<Vec<_>>()
                );
                assert_eq!(fs::read(root.join(".git/index"))?, index);
                assert_eq!(
                    text(&ok(Tool::Git, root, &["rev-parse", "HEAD"])?).trim(),
                    main
                );
                assert!(!root.join(".git/rebase-apply").exists());
                eprintln!("PASS native APFS am -3 {hash} {backend} {phase}");
            }
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[test]
fn native_apfs_am_three_way_refuses_stale_mapped_preimages() {
    eprintln!("SKIP am -3 live/final-unmap requires native APFS");
}
