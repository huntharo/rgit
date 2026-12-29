//! Wave 12 hardening (faults). Crash cuts, injected errors and paused
//! writers for `apply --cached` under `GIT_INDEX_FILE` (PWR-1130) and
//! `stash push -u` (PWR-1125), then damaged bytes under the readers this
//! wave made faster: record reuse in `pack-objects` (PWR-1122), the
//! commit-graph walks (PWR-1123, PWR-1124, PWR-1126) and the header scan of
//! `cat-file --batch-all-objects` (PWR-1121).
//!
//! Every case runs a fresh rgit process and judges it with black-box C Git
//! on the same or a twin repository. Seeds are fixed, so a failure names a
//! case that replays.
use crate::lifecycle_support::proc::{DEADLINE, run_within};
use crate::support::{Result, git, git_command};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

/// A fresh rgit process with the identity and dates of `git_command`, so
/// that both tools write the same commit IDs.
fn ours(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command
        .current_dir(root)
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
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("RGIT_FAILPOINT");
    command
}

/// No background maintenance: a detached `git maintenance` would take and
/// drop its own lock while a test compares the lock files of a crash.
fn quiet(root: &Path) -> Result {
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "maintenance.auto", "false"])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    Ok(())
}

fn passed(output: Output) -> Result<Output> {
    assert!(output.status.success(), "{output:?}");
    Ok(output)
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

struct Lcg(u64);

impl Lcg {
    fn below(&mut self, bound: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as usize % bound
    }
}

/// Lock files below `dir`, with their bytes.
fn locks(dir: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
    let mut found = BTreeMap::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            found.extend(locks(&path)?);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "lock")
        {
            found.insert(path.clone(), fs::read(&path)?);
        }
    }
    Ok(found)
}

/// Every file of the worktree with its bytes, `.git` aside.
fn worktree(root: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
    fn visit(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) -> Result {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.file_name().is_some_and(|name| name == ".git") {
                continue;
            }
            if path.is_dir() {
                visit(root, &path, out)?;
            } else {
                out.insert(path.strip_prefix(root)?.to_owned(), fs::read(&path)?);
            }
        }
        Ok(())
    }
    let mut out = BTreeMap::new();
    visit(root, root, &mut out)?;
    Ok(out)
}

/// A fault must end in Git's ordinary refusal: status 128 and a message.
/// A panic exits 101 and a crash has no code at all.
fn refused(output: &Output) -> bool {
    output.status.code() == Some(128) && !output.stderr.is_empty()
}

/// Replace a file that Git may have marked read-only.
fn replace(path: &Path, bytes: &[u8]) -> Result {
    if path.exists() {
        let mut permissions = fs::metadata(path)?.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions)?;
    }
    fs::write(path, bytes)?;
    Ok(())
}

fn flipped(bytes: &[u8], at: usize, mask: u8) -> Vec<u8> {
    let mut bytes = bytes.to_vec();
    bytes[at] ^= mask;
    bytes
}

// ---------------------------------------------------------------------
// PWR-1130: apply --cached under GIT_INDEX_FILE
// ---------------------------------------------------------------------

/// One file patch each: an edit, a deletion, an addition below a new
/// directory and a mode change. A case applies a seeded, non-empty choice.
const PATCHES: [&str; 4] = [
    "diff --git a/sub/f b/sub/f\n--- a/sub/f\n+++ b/sub/f\n@@ -1 +1 @@\n-old\n+new\n",
    "diff --git a/gone b/gone\ndeleted file mode 100644\n--- a/gone\n+++ /dev/null\n@@ -1 +0,0 @@\n-gone\n",
    "diff --git a/added/new b/added/new\nnew file mode 100644\n--- /dev/null\n+++ b/added/new\n@@ -0,0 +1,2 @@\n+one\n+two\n",
    "diff --git a/mode.sh b/mode.sh\nold mode 100644\nnew mode 100755\n",
];

fn apply_fixture(root: &Path, hash: &str) -> Result<Vec<u8>> {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    quiet(root)?;
    fs::create_dir_all(root.join("sub"))?;
    fs::write(root.join("sub/f"), b"old\n")?;
    fs::write(root.join("cold"), b"cold\n")?;
    fs::write(root.join("gone"), b"gone\n")?;
    fs::write(root.join("mode.sh"), b"#!/bin/sh\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    Ok(fs::read(root.join(".git/index"))?)
}

fn with_index(root: &Path, index: &Path, args: &[&str]) -> Result<Output> {
    Ok(git_command(root)
        .env("GIT_INDEX_FILE", index)
        .args(args)
        .output()?)
}

fn tree_of(root: &Path, index: &Path) -> Result<Vec<u8>> {
    Ok(passed(with_index(root, index, &["write-tree"])?)?.stdout)
}

/// What C Git makes of `patch` on a copy of `original`: the tree of the
/// patched index and the blobs it names.
fn git_applies(
    root: &Path,
    scratch: &Path,
    original: &[u8],
    patch: &str,
) -> Result<(Vec<u8>, Vec<String>)> {
    let expected = scratch.join("expected-index");
    fs::write(&expected, original)?;
    passed(with_index(root, &expected, &["apply", "--cached", patch])?)?;
    let tree = tree_of(root, &expected)?;
    let staged = passed(with_index(root, &expected, &["ls-files", "--stage"])?)?.stdout;
    let blobs = String::from_utf8(staged)?
        .lines()
        .filter_map(|row| row.split_ascii_whitespace().nth(1).map(str::to_owned))
        .collect();
    fs::remove_file(&expected)?;
    Ok((tree, blobs))
}

/// ADR 0003 for the named index, at every cut and for both ways a cut can
/// end: a crash, which leaves what the dead writer held, and an injected
/// error, after which the live writer must hold nothing.
///
/// The named index is the old file or the one C Git writes, never a third.
/// The repository's own index keeps its bytes. Blobs exist before the first
/// cut. Locks of other writers keep their bytes, and the lock of a dead
/// writer refuses the next run until the operator retires it. A rerun, or C
/// Git reversing the patch, converges on C Git's trees.
///
/// Catches: writing the named index in place or without its lock, storing
/// blobs after the name, removing a stale lock, and locking or rewriting
/// `.git/index` for an alternate index.
#[cfg(debug_assertions)]
#[test]
fn apply_cached_alternate_index_cut_matrix_is_old_or_new_and_keeps_foreign_locks() -> Result {
    use crate::lifecycle_support::crash::{expect_abort, expect_injected};
    let mut random = Lcg(0x57a5_c12d);
    let mut seen = BTreeSet::new();
    for hash in ["sha1", "sha256"] {
        for place in ["outside", ".git/alternate", "in-worktree.idx"] {
            for cut in [
                "apply.index-file-before-lock",
                "apply.index-file-locked",
                "apply.index-file-published",
            ] {
                for crash in [true, false] {
                    let choice = 1 + random.below(15);
                    let patch: String = (0..4)
                        .filter(|bit| choice >> bit & 1 == 1)
                        .map(|bit| PATCHES[bit])
                        .collect();
                    let case = format!("{hash} {place} {cut} crash={crash} patches={choice:04b}");
                    let (dir, outside) = (tempfile::tempdir()?, tempfile::tempdir()?);
                    let root = dir.path();
                    let original = apply_fixture(root, hash)?;
                    fs::write(root.join(".git/edit.patch"), &patch)?;
                    let (expected, blobs) =
                        git_applies(root, outside.path(), &original, ".git/edit.patch")?;
                    let head = git(root, &["rev-parse", "HEAD^{tree}"])?.stdout;
                    assert_ne!(expected, head, "{case}");

                    let alternate = if place == "outside" {
                        outside.path().join("alternate")
                    } else {
                        root.join(place)
                    };
                    let mut lock = alternate.clone().into_os_string();
                    lock.push(".lock");
                    let lock = PathBuf::from(lock);
                    fs::write(&alternate, &original)?;
                    // Other writers: one elsewhere in the repository and one
                    // on a sibling of the named index.
                    let mut sibling = alternate.clone().into_os_string();
                    sibling.push("2.lock");
                    let foreign = [root.join(".git/audit.lock"), PathBuf::from(sibling)];
                    for path in &foreign {
                        fs::write(path, b"another writer")?;
                    }
                    let untouched = |context: &str| -> Result {
                        for path in &foreign {
                            assert_eq!(fs::read(path)?, b"another writer", "{case} {context}");
                        }
                        assert_eq!(
                            fs::read(root.join(".git/index"))?,
                            original,
                            "{case} {context}: the repository's own index changed"
                        );
                        assert!(!root.join(".git/index.lock").exists(), "{case} {context}");
                        assert!(!root.join(".git/rgit-apply").exists(), "{case} {context}");
                        Ok(())
                    };
                    let apply = |failpoint: Option<String>| -> Result<Output> {
                        let mut command = ours(root);
                        if let Some(failpoint) = failpoint {
                            command.env("RGIT_FAILPOINT", failpoint);
                        }
                        command.env("GIT_INDEX_FILE", &alternate).args([
                            "apply",
                            "--cached",
                            ".git/edit.patch",
                        ]);
                        run_within(&mut command, DEADLINE)
                    };

                    let output = if crash {
                        let output = apply(Some(cut.to_owned()))?;
                        expect_abort(&output, cut)?;
                        output
                    } else {
                        let output = apply(Some(format!("{cut}:error")))?;
                        expect_injected(&output, cut)?;
                        output
                    };
                    assert!(output.stdout.is_empty(), "{case}: {output:?}");
                    untouched("after the cut")?;
                    // Objects before names, at every cut.
                    for blob in &blobs {
                        git(root, &["cat-file", "-e", blob])?;
                    }
                    git(root, &["fsck", "--strict", "--no-dangling"])?;

                    let published = cut == "apply.index-file-published";
                    if published {
                        assert_eq!(tree_of(root, &alternate)?, expected, "{case}");
                    } else {
                        assert_eq!(fs::read(&alternate)?, original, "{case}");
                    }
                    // Only a crash under the lock leaves one behind.
                    let held = crash && cut == "apply.index-file-locked";
                    assert_eq!(lock.exists(), held, "{case}");
                    if held {
                        let bytes = fs::read(&lock)?;
                        let next = apply(None)?;
                        assert!(refused(&next), "{case}: {next:?}");
                        assert!(
                            stderr(&next).contains(".lock"),
                            "{case}: the refusal does not name the lock: {next:?}"
                        );
                        assert_eq!(fs::read(&lock)?, bytes, "{case}: a stale lock was replaced");
                        assert_eq!(fs::read(&alternate)?, original, "{case}");
                        untouched("after the refused rerun")?;
                        // Only the operator retires it.
                        fs::remove_file(&lock)?;
                    }

                    if published {
                        // C Git reads what was published and takes it back.
                        passed(with_index(
                            root,
                            &alternate,
                            &["apply", "--cached", "-R", ".git/edit.patch"],
                        )?)?;
                        assert_eq!(tree_of(root, &alternate)?, head, "{case}");
                    } else {
                        let rerun = passed(apply(None)?)?;
                        assert!(rerun.stderr.is_empty(), "{case}: {rerun:?}");
                        assert_eq!(tree_of(root, &alternate)?, expected, "{case}");
                    }
                    assert!(!lock.exists(), "{case}");
                    untouched("after recovery")?;
                    let left: BTreeSet<_> = locks(&root.join(".git"))?.into_keys().collect();
                    let theirs: BTreeSet<_> = foreign
                        .iter()
                        .filter(|path| path.starts_with(root.join(".git")))
                        .cloned()
                        .collect();
                    assert_eq!(left, theirs, "{case}");
                    seen.insert(choice);
                }
            }
        }
    }
    // The seed reaches single and combined patches.
    assert!(seen.len() >= 8, "{seen:?}");
    Ok(())
}

/// A writer paused while it holds the named index's lock. Readers see the
/// old index. C Git and a second rgit are both refused by that lock, which
/// keeps its bytes. Released, the writer publishes exactly its plan, and the
/// writer it shut out then adds its change beside it.
///
/// Catches: publishing without the lock, a lock file that C Git does not
/// recognise, and a second writer that steals or waits out the lock.
#[cfg(debug_assertions)]
#[test]
fn apply_cached_alternate_index_lock_excludes_git_and_rgit_until_release() -> Result {
    use crate::lifecycle_support::crash::{Paused, run_expect_no_pause};
    for hash in ["sha1", "sha256"] {
        let (dir, outside) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let root = dir.path();
        let original = apply_fixture(root, hash)?;
        fs::write(root.join(".git/edit.patch"), PATCHES.concat())?;
        let (expected, _) = git_applies(root, outside.path(), &original, ".git/edit.patch")?;
        let alternate = outside.path().join("alternate");
        let lock = outside.path().join("alternate.lock");
        fs::write(&alternate, &original)?;
        let listed = |index: &Path| -> Result<Vec<u8>> {
            Ok(passed(with_index(root, index, &["ls-files", "--stage"])?)?.stdout)
        };
        let before = listed(&alternate)?;

        let mut command = ours(root);
        command
            .env("GIT_INDEX_FILE", &alternate)
            .args(["apply", "--cached", ".git/edit.patch"]);
        let paused = Paused::spawn(&mut command, "apply.index-file-locked")?;
        let held = fs::read(&lock)?;
        assert_eq!(fs::read(&alternate)?, original, "{hash}");
        assert_eq!(listed(&alternate)?, before, "{hash}");

        fs::write(root.join("cold"), b"another writer\n")?;
        let theirs = with_index(root, &alternate, &["add", "cold"])?;
        assert_eq!(theirs.status.code(), Some(128), "{hash}: {theirs:?}");
        let mut second = ours(root);
        second
            .env("GIT_INDEX_FILE", &alternate)
            .args(["apply", "--cached", ".git/edit.patch"]);
        let second = run_expect_no_pause(&mut second, "apply.index-file-locked")?;
        assert!(refused(&second), "{hash}: {second:?}");
        assert_eq!(fs::read(&lock)?, held, "{hash}");
        assert_eq!(fs::read(&alternate)?, original, "{hash}");

        let output = paused.release()?;
        assert!(output.status.success(), "{hash}: {output:?}");
        assert!(!lock.exists(), "{hash}");
        assert_eq!(tree_of(root, &alternate)?, expected, "{hash}");
        assert_eq!(fs::read(root.join(".git/index"))?, original, "{hash}");

        passed(with_index(root, &alternate, &["add", "cold"])?)?;
        let names = passed(with_index(
            root,
            &alternate,
            &["diff", "--cached", "--name-only"],
        )?)?;
        assert_eq!(
            names.stdout, b"added/new\ncold\ngone\nmode.sh\nsub/f\n",
            "{hash}"
        );
        git(root, &["fsck", "--strict", "--no-dangling"])?;
    }
    Ok(())
}

/// A lock on the repository's own index belongs to another command. C Git
/// patches a named index beside it, and so must rgit, without touching it.
///
/// Catches: taking `.git/index.lock` on the alternate-index route.
#[test]
fn apply_cached_alternate_index_ignores_a_lock_on_the_repository_index_like_git() -> Result {
    let (ours_dir, oracle, outside) = (
        tempfile::tempdir()?,
        tempfile::tempdir()?,
        tempfile::tempdir()?,
    );
    let mut trees = Vec::new();
    for (tool, root) in [("git", oracle.path()), ("rgit", ours_dir.path())] {
        let original = apply_fixture(root, "sha1")?;
        fs::write(root.join(".git/edit.patch"), PATCHES.concat())?;
        let alternate = outside.path().join(tool);
        fs::write(&alternate, &original)?;
        fs::write(root.join(".git/index.lock"), b"another writer")?;
        let mut command = if tool == "git" {
            git_command(root)
        } else {
            ours(root)
        };
        command
            .env("GIT_INDEX_FILE", &alternate)
            .args(["apply", "--cached", ".git/edit.patch"]);
        let output = run_within(&mut command, DEADLINE)?;
        assert!(output.status.success(), "{tool}: {output:?}");
        assert_eq!(
            fs::read(root.join(".git/index.lock"))?,
            b"another writer",
            "{tool}"
        );
        assert_eq!(fs::read(root.join(".git/index"))?, original, "{tool}");
        trees.push(tree_of(root, &alternate)?);
    }
    assert_eq!(trees[0], trees[1]);
    Ok(())
}

// ---------------------------------------------------------------------
// PWR-1125: stash push -u
// ---------------------------------------------------------------------

const STASH_IDS: [&str; 5] = [
    "rev-parse",
    "refs/stash",
    "refs/stash^{tree}",
    "refs/stash^2",
    "refs/stash^3",
];
const STATUS: [&str; 4] = [
    "status",
    "--porcelain",
    "--untracked-files=all",
    "--ignored",
];
const PUSH: [&str; 5] = ["stash", "push", "-u", "-m", "w12"];

/// Thirty committed files, an ignore rule, and then a seeded worktree:
/// staged and unstaged edits, deletions of both kinds, a staged addition,
/// a staged mode change, untracked files below new directories and ignored
/// files, which `-u` must leave where they are.
fn stash_fixture(root: &Path, hash: &str, seed: u64) -> Result {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    quiet(root)?;
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    let name = |number: usize| format!("d{}/f{number:02}", number % 5);
    for number in 0..30 {
        fs::create_dir_all(root.join(format!("d{}", number % 5)))?;
        fs::write(root.join(name(number)), format!("file {number}\n"))?;
    }
    fs::write(root.join(".gitignore"), "*.ign\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base subject"])?;

    let mut random = Lcg(seed);
    // Each tracked file takes at most one kind of change.
    let mut free: Vec<usize> = (0..30).collect();
    let mut take = |random: &mut Lcg| free.swap_remove(random.below(free.len()));
    for step in 0..6 + random.below(4) {
        match random.below(7) {
            0 => fs::write(root.join(name(take(&mut random))), format!("edit {step}\n"))?,
            1 => {
                let path = name(take(&mut random));
                fs::write(root.join(&path), format!("staged {step}\n"))?;
                git(root, &["add", &path])?;
                if random.below(2) == 0 {
                    fs::write(root.join(&path), format!("staged {step}, then edited\n"))?;
                }
            }
            2 => fs::remove_file(root.join(name(take(&mut random))))?,
            3 => {
                git(root, &["rm", "-q", &name(take(&mut random))])?;
            }
            4 => {
                let path = format!("staged-new/{step}");
                fs::create_dir_all(root.join("staged-new"))?;
                fs::write(root.join(&path), format!("added {step}\n"))?;
                git(root, &["add", &path])?;
            }
            5 => {
                let path = name(take(&mut random));
                git(root, &["update-index", "--chmod=+x", &path])?;
            }
            _ => {
                fs::create_dir_all(root.join(format!("fresh/{step}")))?;
                fs::write(root.join(format!("fresh/{step}/kept.ign")), b"ignored\n")?;
            }
        }
    }
    // Always something untracked, so that the entry has a third parent.
    fs::create_dir_all(root.join("new/dir"))?;
    fs::write(root.join("new/dir/untracked"), b"new\n")?;
    fs::write(root.join("top.ign"), b"ignored\n")?;
    Ok(())
}

/// `stash push -u` cut at each failpoint of the save, by a crash and by an
/// injected error, on seeded worktrees. C Git on a twin names the entry.
///
/// Before the save nothing is saved and nothing moved. After it the entry
/// is exactly C Git's, with one reflog line, and the worktree is either
/// still dirty or already the one C Git leaves. The index is published
/// last, so it keeps its bytes at every cut. Other writers' locks keep
/// theirs, a live writer leaves none of its own, and Git's strict fsck
/// passes. Recovery with C Git returns the worktree and index that the
/// save started from.
///
/// Catches: cleaning the worktree before the entry is durable, a partial
/// entry (a ref without its reflog, other parents than C Git's), rewriting
/// the index early, and locks leaked on the error path.
#[cfg(debug_assertions)]
#[test]
fn stash_push_untracked_cut_matrix_saves_all_or_nothing_on_seeded_worktrees() -> Result {
    use crate::lifecycle_support::crash::{expect_abort, expect_injected};
    for (hash, seed) in [
        ("sha1", 0x57a5_0001_u64),
        ("sha1", 0x57a5_0002),
        ("sha256", 0x57a5_0003),
    ] {
        let oracle = tempfile::tempdir()?;
        let other = oracle.path();
        stash_fixture(other, hash, seed)?;
        let dirty = git(other, &STATUS)?.stdout;
        let dirty_files = worktree(other)?;
        git(other, &PUSH)?;
        let expected = git(other, &STASH_IDS)?.stdout;
        let reflog = ["reflog", "show", "--format=%gs", "refs/stash"];
        let expected_reflog = git(other, &reflog)?.stdout;
        let clean_files = worktree(other)?;
        assert_ne!(clean_files, dirty_files, "seed {seed:#x} changes nothing");
        assert!(clean_files.contains_key(Path::new("top.ign")));

        for cut in [
            "stash.before-save",
            "stash.after-save",
            "stash.after-worktree",
        ] {
            for crash in [true, false] {
                let case = format!("{hash} seed={seed:#x} {cut} crash={crash}");
                let dir = tempfile::tempdir()?;
                let root = dir.path();
                stash_fixture(root, hash, seed)?;
                assert_eq!(git(root, &STATUS)?.stdout, dirty, "{case}: twin fixture");
                let index = fs::read(root.join(".git/index"))?;
                fs::write(root.join(".git/audit.lock"), b"another writer")?;
                let before = locks(&root.join(".git"))?;

                let mut command = ours(root);
                command.args(PUSH);
                let output = if crash {
                    let output = run_within(command.env("RGIT_FAILPOINT", cut), DEADLINE)?;
                    expect_abort(&output, cut)?;
                    output
                } else {
                    let spec = format!("{cut}:error");
                    let output = run_within(command.env("RGIT_FAILPOINT", spec), DEADLINE)?;
                    expect_injected(&output, cut)?;
                    output
                };
                let after = locks(&root.join(".git"))?;
                for (path, bytes) in &before {
                    assert_eq!(after.get(path), Some(bytes), "{case}: {path:?}");
                }
                if !crash {
                    assert_eq!(
                        after, before,
                        "{case}: a live writer left a lock: {output:?}"
                    );
                }
                // Only the operator retires a dead writer's locks.
                for path in after.keys().filter(|path| !before.contains_key(*path)) {
                    fs::remove_file(path)?;
                }
                git(root, &["fsck", "--strict", "--no-dangling"])?;
                assert_eq!(fs::read(root.join(".git/index"))?, index, "{case}");

                let saved = cut != "stash.before-save";
                assert_eq!(
                    !git(root, &["stash", "list"])?.stdout.is_empty(),
                    saved,
                    "{case}"
                );
                if saved {
                    assert_eq!(git(root, &STASH_IDS)?.stdout, expected, "{case}");
                    assert_eq!(git(root, &reflog)?.stdout, expected_reflog, "{case}");
                }
                let files = worktree(root)?;
                if cut == "stash.after-worktree" {
                    assert_eq!(files, clean_files, "{case}");
                } else {
                    assert_eq!(files, dirty_files, "{case}");
                    assert_eq!(git(root, &STATUS)?.stdout, dirty, "{case}");
                }

                // Recover, with C Git wherever the entry already exists.
                if saved {
                    git(root, &["reset", "-q", "--hard"])?;
                    git(root, &["clean", "-qfd"])?;
                } else {
                    let rerun = run_within(ours(root).args(PUSH), DEADLINE)?;
                    assert!(rerun.status.success(), "{case}: {rerun:?}");
                    assert_eq!(git(root, &STASH_IDS)?.stdout, expected, "{case}");
                    assert_eq!(git(root, &reflog)?.stdout, expected_reflog, "{case}");
                }
                assert_eq!(worktree(root)?, clean_files, "{case}");
                git(root, &["stash", "pop", "-q", "--index"])?;
                assert_eq!(worktree(root)?, dirty_files, "{case}");
                assert_eq!(git(root, &STATUS)?.stdout, dirty, "{case}");
                assert!(git(root, &["stash", "list"])?.stdout.is_empty(), "{case}");
                git(root, &["fsck", "--strict", "--no-dangling"])?;
                assert_eq!(locks(&root.join(".git"))?, before, "{case}");
            }
        }
    }
    Ok(())
}

/// Another writer holds the index or the stash ref. The save refuses, as C
/// Git's does on a twin, and leaves the lock, the worktree, the index and
/// the stash list as they were.
///
/// Catches: removing or overwriting a foreign lock, and cleaning the
/// worktree after a save that could not be published.
#[test]
fn stash_push_untracked_refuses_under_a_foreign_lock_and_moves_nothing() -> Result {
    for lock in ["index.lock", "refs/stash.lock"] {
        let (ours_dir, oracle) = (tempfile::tempdir()?, tempfile::tempdir()?);
        for (tool, root) in [("git", oracle.path()), ("rgit", ours_dir.path())] {
            stash_fixture(root, "sha1", 0x57a5_0004)?;
            let dirty = git(root, &STATUS)?.stdout;
            let files = worktree(root)?;
            let index = fs::read(root.join(".git/index"))?;
            let staged = git(root, &["ls-files", "--stage"])?.stdout;
            let held = root.join(".git").join(lock);
            fs::write(&held, b"another writer")?;
            let mut command = if tool == "git" {
                git_command(root)
            } else {
                ours(root)
            };
            let output = run_within(command.args(PUSH), DEADLINE)?;
            assert!(!output.status.success(), "{tool} {lock}: {output:?}");
            assert!(!output.stderr.is_empty(), "{tool} {lock}");
            if tool == "rgit" {
                assert!(refused(&output), "{lock}: {output:?}");
            }
            assert_eq!(fs::read(&held)?, b"another writer", "{tool} {lock}");
            assert_eq!(worktree(root)?, files, "{tool} {lock}");
            // C Git refreshes stat data in the index before it meets the
            // stash lock. rgit writes nothing at all.
            if tool == "rgit" {
                assert_eq!(fs::read(root.join(".git/index"))?, index, "{lock}");
            }
            fs::remove_file(&held)?;
            assert_eq!(
                git(root, &["ls-files", "--stage"])?.stdout,
                staged,
                "{tool} {lock}"
            );
            assert_eq!(git(root, &STATUS)?.stdout, dirty, "{tool} {lock}");
            assert!(
                git(root, &["stash", "list"])?.stdout.is_empty(),
                "{tool} {lock}"
            );
            git(root, &["fsck", "--strict", "--no-dangling"])?;
            // Without the lock the same save goes through.
            passed(run_within(ours(root).args(PUSH), DEADLINE)?)?;
            git(root, &["stash", "pop", "-q", "--index"])?;
            assert_eq!(worktree(root)?, files, "{tool} {lock}");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Damaged packs
// ---------------------------------------------------------------------

/// A record of `git verify-pack -v`.
#[derive(Clone, Debug)]
struct Record {
    id: String,
    kind: String,
    stored: usize,
    offset: usize,
    delta: bool,
}

fn records(root: &Path, pack: &Path) -> Result<Vec<Record>> {
    let index = pack.with_extension("idx");
    let rows = git(root, &["verify-pack", "-v", index.to_str().ok_or("path")?])?.stdout;
    let mut records: Vec<Record> = String::from_utf8(rows)?
        .lines()
        .map(|row| row.split_ascii_whitespace().collect::<Vec<_>>())
        .filter(|row| matches!(row.get(1), Some(&("commit" | "tree" | "blob" | "tag"))))
        .map(|row| -> Result<Record> {
            Ok(Record {
                id: row[0].to_owned(),
                kind: row[1].to_owned(),
                stored: row[3].parse()?,
                offset: row[4].parse()?,
                delta: row.len() > 5,
            })
        })
        .collect::<Result<_>>()?;
    records.sort_by_key(|record| record.offset);
    Ok(records)
}

fn packs(root: &Path) -> Result<Vec<PathBuf>> {
    let mut packs = Vec::new();
    for entry in fs::read_dir(root.join(".git/objects/pack"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "pack") {
            packs.push(path);
        }
    }
    packs.sort_by_key(|path| fs::metadata(path).map(|meta| meta.len()).unwrap_or(0));
    Ok(packs)
}

/// The byte edits that reach each part of one stored record: its type and
/// size header, the bytes after it (the rest of the size, a delta's base
/// reference or the start of the stream), and the middle and end of the
/// compressed stream.
fn record_edits(label: &str, record: &Record, brief: bool, edits: &mut Vec<(String, usize, u8)>) {
    let at = record.offset;
    for (name, offset, mask) in [
        ("type^1", 0, 0x10),
        ("type^2", 0, 0x20),
        ("type^4", 0, 0x40),
        ("size", 0, 0x01),
        ("continue", 0, 0x80),
        ("second", 1, 0x01),
        ("second-high", 1, 0x80),
        ("third", 2, 0x04),
        ("fourth", 3, 0x40),
        ("stream-middle", record.stored / 2, 0x10),
        ("stream-end", record.stored - 1, 0x01),
    ] {
        if !(brief && ["type^2", "second-high", "fourth"].contains(&name)) {
            edits.push((format!("{label} {name}"), at + offset, mask));
        }
    }
}

fn numbered(lines: usize, changed: usize) -> String {
    (0..lines).fold(String::new(), |mut text, line| {
        let _ = writeln!(
            text,
            "line {line} of a file, revision {}",
            changed * (line % 7)
        );
        text
    })
}

/// A strictly valid pack's object names, or `None` when C Git's
/// `index-pack --strict` rejects the bytes.
fn strict_names(root: &Path, pack: &[u8], name: &str) -> Result<Option<BTreeSet<String>>> {
    let path = root.join(".git").join(format!("{name}.pack"));
    let index = path.with_extension("idx");
    // Git marks what it indexed read-only.
    for stale in [&path, &index] {
        if stale.exists() {
            replace(stale, b"")?;
            fs::remove_file(stale)?;
        }
    }
    fs::write(&path, pack)?;
    let (pack, index) = (path.to_str().ok_or("path")?, index.to_str().ok_or("path")?);
    let indexed = git_command(root)
        .args(["index-pack", "--strict", "-o", index, pack])
        .output()?;
    if !indexed.status.success() {
        return Ok(None);
    }
    let rows = String::from_utf8(git(root, &["verify-pack", "-v", index])?.stdout)?;
    Ok(Some(
        rows.lines()
            .map(|row| row.split_ascii_whitespace().collect::<Vec<_>>())
            .filter(|row| matches!(row.get(1), Some(&("commit" | "tree" | "blob" | "tag"))))
            .map(|row| row[0].to_owned())
            .collect(),
    ))
}

fn listed(root: &Path, range: &[&str], filter: Option<&str>) -> Result<BTreeSet<String>> {
    let mut args = vec!["rev-list", "--objects"];
    args.extend(filter);
    args.extend(range);
    let rows = String::from_utf8(git(root, &args)?.stdout)?;
    Ok(rows
        .lines()
        .filter_map(|row| row.split(' ').next())
        .map(str::to_owned)
        .collect())
}

/// Six commits that each rewrite two files, above `unrelated` blobs in an
/// older pack of their own. With enough of those the older pack's index is
/// consulted by position and a small range takes the record-by-record
/// reuse. Without them the range is the whole store, which is copied after
/// a check of each whole pack: by position in the pack when `single` leaves
/// one pack and nothing loose, and by the ordinary planner when two packs
/// remain.
fn reuse_fixture(root: &Path, hash: &str, unrelated: usize, single: bool) -> Result {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    quiet(root)?;
    let mut stream = String::from(
        "commit refs/heads/main\ncommitter Test <test@example.invalid> 1767225600 +0000\n\
         data 5\nbase\n",
    );
    for blob in 0..unrelated.max(2) {
        let data = format!("blob {blob}\n");
        write!(
            stream,
            "M 100644 inline d{}/f{blob}\ndata {}\n{data}",
            blob / 256,
            data.len()
        )?;
    }
    let imported = crate::wave6_support::pipe(
        git_command(root).args(["fast-import", "--quiet"]),
        stream.as_bytes(),
    )?;
    assert!(imported.status.success(), "{imported:?}");
    if unrelated == 0 && !single {
        // So few objects arrive loose. Give them a pack of their own.
        git(root, &["repack", "-qd"])?;
    }
    let mut stream = String::new();
    for commit in 0..6 {
        let message = format!("c{commit}");
        write!(
            stream,
            "commit refs/heads/main\ncommitter Test <test@example.invalid> {} +0000\n\
             data {}\n{message}\n",
            1_767_225_700 + commit,
            message.len()
        )?;
        if commit == 0 {
            stream.push_str("from refs/heads/main^0\n");
        }
        for (path, data) in [
            ("d0/f0", numbered(300, commit)),
            ("d0/f1", numbered(40 + commit, commit)),
        ] {
            write!(
                stream,
                "M 100644 inline {path}\ndata {}\n{data}",
                data.len()
            )?;
        }
        stream.push('\n');
    }
    let imported = crate::wave6_support::pipe(
        git_command(root).args(["fast-import", "--quiet"]),
        stream.as_bytes(),
    )?;
    assert!(imported.status.success(), "{imported:?}");
    if single {
        git(root, &["repack", "-qad"])?;
    } else if unrelated == 0 {
        // The six commits arrived loose. Pack them beside the first pack.
        git(root, &["repack", "-qd"])?;
    } else {
        // Delta the six commits' objects among themselves, apart from the
        // large pack.
        let large = packs(root)?.pop().ok_or("large pack")?;
        fs::write(large.with_extension("keep"), b"")?;
        git(root, &["repack", "-qad"])?;
        fs::remove_file(large.with_extension("keep"))?;
    }
    Ok(())
}

/// Record reuse, with a damaged record in the pack it copies from, on one
/// of its three routes: `sparse`, a selection far below an eighth of the
/// stored objects, where each record is checked on its own, and the whole
/// store in `two packs` or in a `single pack`, where each pack is checked
/// whole, by the ordinary planner and by the single-pack copy.
///
/// ADR 0002, "compressed reuse ... retain full verification": the command
/// fails with Git's status, or it writes a pack that C Git's strict indexer
/// accepts and that holds exactly the objects C Git lists. What reached
/// stdout before a failure never passes for a pack.
///
/// Catches: copying a record without its CRC or its rebuilt object ID,
/// reusing a delta whose base was not checked, and ending a failed pack
/// with a valid trailer.
///
/// Returns the outcomes by whether the pack was blobless.
fn reuse_under_damage(
    hash: &str,
    route: &str,
    flag_sets: &[&[&str]],
) -> Result<BTreeMap<(bool, &'static str), usize>> {
    let (unrelated, range): (usize, &[&str]) = match (route, hash) {
        ("sparse", "sha1") => (40_000, &["HEAD", "^HEAD~4"]),
        ("sparse", _) => (28_000, &["HEAD", "^HEAD~4"]),
        _ => (0, &["HEAD"]),
    };
    let mut outcomes = BTreeMap::new();
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    reuse_fixture(root, hash, unrelated, route == "single pack")?;
    let packs = packs(root)?;
    assert_eq!(
        packs.len(),
        1 + usize::from(route != "single pack"),
        "{hash}"
    );
    // The pack that holds the six commits.
    let small = &packs[usize::from(route == "two packs")];
    let good = fs::read(small)?;
    let stored = records(root, small)?;
    let selected = listed(root, range, None)?;
    assert!(
        stored.iter().any(|record| record.kind == "commit"),
        "{hash}"
    );
    if route == "sparse" {
        // Far below the threshold, in a store with a positional index.
        let index = packs[1].with_extension("idx");
        assert!(fs::metadata(index)?.len() >= 1024 * 1024, "{hash}");
        assert!(selected.len() * 8 * 8 < unrelated, "{hash}");
    } else {
        assert!(stored.iter().all(|record| selected.contains(&record.id)));
    }

    let mut edits = Vec::new();
    for kind in ["commit", "tree", "blob"] {
        for delta in [false, true] {
            let found = stored.iter().find(|record| {
                record.kind == kind && record.delta == delta && selected.contains(&record.id)
            });
            if let Some(record) = found {
                let label = format!("{kind}{}", if delta { " delta" } else { "" });
                record_edits(&label, record, true, &mut edits);
            }
        }
    }
    // A delta and a full blob are among them, or the fixture is wrong.
    assert!(edits.len() >= 4 * 8, "{hash}: {}", edits.len());
    edits.push(("trailer".into(), good.len() - 1, 0x01));
    let last = stored.last().ok_or("records")?;
    let mut cases: Vec<(String, Vec<u8>)> = edits
        .iter()
        .map(|(name, at, mask)| (name.clone(), flipped(&good, *at, *mask)))
        .collect();
    for cut in [
        good.len() - 1,
        good.len() - 21,
        last.offset + 3,
        last.offset,
    ] {
        cases.push((format!("truncated at {cut}"), good[..cut].to_vec()));
    }

    let input = range.join("\n") + "\n";
    for flags in flag_sets {
        let filter = flags.iter().copied().find(|f| f.starts_with("--filter"));
        let expected = listed(root, range, filter)?;
        let pack = |bytes: &[u8]| -> Result<Output> {
            replace(small, bytes)?;
            let mut command = ours(root);
            command
                .args(["pack-objects", "--stdout", "--revs", "-q"])
                .args(*flags);
            let output = crate::wave6_support::pipe(&mut command, input.as_bytes())?;
            replace(small, &good)?;
            Ok(output)
        };
        // The undamaged store first: the oracle itself must hold.
        let clean = passed(pack(&good)?)?;
        assert_eq!(
            strict_names(root, &clean.stdout, "w12-clean")?.as_ref(),
            Some(&expected),
            "{hash} {flags:?}"
        );
        for (name, bytes) in &cases {
            let case = format!("{hash} {route} {flags:?} {name}");
            let output = pack(bytes)?;
            let names = strict_names(root, &output.stdout, "w12-damaged")?;
            let outcome = if output.status.success() {
                assert_eq!(names.as_ref(), Some(&expected), "{case}: {output:?}");
                "valid pack"
            } else {
                assert!(refused(&output), "{case}: {:?}", output.status);
                assert!(names.is_none(), "{case}: a failed run wrote a valid pack");
                "refused"
            };
            *outcomes
                .entry((filter.is_some(), outcome))
                .or_insert(0usize) += 1;
        }
    }
    eprintln!("pack-objects {hash} {route} reuse under damage (blobless, outcome): {outcomes:?}");
    Ok(outcomes)
}

/// Blobs and their deltas are most of the damage. With them selected a
/// route must refuse most cases, and may not let one through just because
/// nothing checks: the count keeps the sweep honest.
fn mostly_refused(outcomes: &BTreeMap<(bool, &'static str), usize>, floor: usize) {
    let refused = outcomes.get(&(false, "refused")).copied().unwrap_or(0);
    assert!(refused >= floor, "{outcomes:?}");
}

/// See [`reuse_under_damage`].
#[test]
fn pack_objects_sparse_reuse_of_damaged_records_fails_or_writes_exactly_gits_objects() -> Result {
    mostly_refused(&reuse_under_damage("sha1", "sparse", &[&[]])?, 30);
    Ok(())
}

/// See [`reuse_under_damage`]. A blobless pack neither selects nor reads a
/// damaged blob, so those cases must still write C Git's pack.
#[test]
fn pack_objects_blobless_sparse_reuse_reads_no_damaged_blob_and_refuses_the_rest() -> Result {
    let outcomes = reuse_under_damage("sha1", "sparse", &[&["--filter=blob:none"]])?;
    for outcome in ["refused", "valid pack"] {
        let count = outcomes.get(&(true, outcome)).copied().unwrap_or(0);
        assert!(count >= 8, "{outcomes:?}");
    }
    Ok(())
}

/// See [`reuse_under_damage`].
#[test]
fn pack_objects_sparse_reuse_of_damaged_sha256_records_fails_or_writes_exactly_gits_objects()
-> Result {
    mostly_refused(
        &reuse_under_damage("sha256", "sparse", &[&["--delta-base-offset"]])?,
        30,
    );
    Ok(())
}

/// See [`reuse_under_damage`].
#[test]
fn pack_objects_whole_store_reuse_of_damaged_records_fails_or_writes_exactly_gits_objects() -> Result
{
    mostly_refused(
        &reuse_under_damage("sha1", "two packs", &[&["--delta-base-offset"]])?,
        30,
    );
    mostly_refused(&reuse_under_damage("sha256", "two packs", &[&[]])?, 30);
    mostly_refused(&reuse_under_damage("sha1", "single pack", &[&[]])?, 30);
    Ok(())
}

/// The header scan of `cat-file --batch-all-objects --batch-check`, in
/// name order and `--unordered`, over a pack with one damaged byte in a
/// record header, in the stream behind it or in the pack's own frame, and
/// over a truncated pack and a damaged loose object.
///
/// ADR 0002 keeps "pack framing, trailer, record CRC and reconstructed
/// object ID checks" for point reads. The scan reads no payload, so it can
/// keep the framing checks only: the signature, version, count, bounds and
/// trailer, a known entry kind and a base inside the pack. It ends in Git's
/// refusal, in the listing of the undamaged pack, or in the listing C Git
/// prints from the same damaged bytes, where a size field is all that
/// changed and neither tool inflates the payload to notice. The one known
/// difference from C Git is held to its exact shape: a damaged delta of a
/// few bytes, whose size rgit prints and C Git calls missing.
///
/// Catches: a panic or an endless scan on a damaged varint or base offset,
/// and a silently different listing that C Git does not also print.
#[test]
fn header_scan_of_a_damaged_pack_refuses_or_lists_what_git_lists() -> Result {
    const DISK: &str = "--batch-check=%(objectname) %(objecttype) %(objectsize) %(objectsize:disk)";
    let mut outcomes = BTreeMap::new();
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        quiet(root)?;
        for version in 0..12 {
            fs::write(root.join("rewritten"), numbered(150, version))?;
            fs::write(root.join(format!("added{version}")), numbered(20, version))?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", "next"])?;
        }
        git(root, &["tag", "-am", "annotated", "v1"])?;
        git(root, &["repack", "-qad", "--depth=50", "--window=20"])?;
        fs::write(root.join("loose"), b"one loose object\n")?;
        git(root, &["add", "loose"])?;
        let pack = packs(root)?.pop().ok_or("pack")?;
        let good = fs::read(&pack)?;
        let stored = records(root, &pack)?;

        let mut edits = Vec::new();
        let full = stored.iter().find(|r| !r.delta && r.kind == "blob");
        let delta = stored.iter().find(|r| r.delta);
        for (label, record) in [
            ("first", stored.first()),
            ("full blob", full),
            ("delta", delta),
            ("last", stored.last()),
        ] {
            record_edits(label, record.ok_or("record")?, false, &mut edits);
        }
        for (name, at) in [
            ("signature", 0),
            ("version", 7),
            ("count", 11),
            ("trailer", good.len() - 1),
        ] {
            edits.push((name.into(), at, 0x01));
        }
        let last = stored.last().ok_or("records")?;
        let middle = &stored[stored.len() / 2];
        let mut cases: Vec<(String, PathBuf, Vec<u8>)> = edits
            .iter()
            .map(|(name, at, mask)| (name.clone(), pack.clone(), flipped(&good, *at, *mask)))
            .collect();
        for cut in [
            good.len() - 1,
            good.len() - 21,
            last.offset + 1,
            last.offset,
            middle.offset + 2,
            12,
            11,
            4,
            0,
        ] {
            cases.push((
                format!("truncated at {cut}"),
                pack.clone(),
                good[..cut].to_vec(),
            ));
        }
        let blob = String::from_utf8(git(root, &["rev-parse", ":loose"])?.stdout)?;
        let (fan, rest) = blob.trim().split_at(2);
        let loose = root.join(".git/objects").join(fan).join(rest);
        let loose_good = fs::read(&loose)?;
        for (name, bytes) in [
            ("loose first byte", flipped(&loose_good, 0, 0x08)),
            ("loose header", flipped(&loose_good, 3, 0x20)),
            ("loose cut to one byte", loose_good[..1].to_vec()),
            ("loose empty", Vec::new()),
        ] {
            cases.push((name.into(), loose.clone(), bytes));
        }

        for format in ["--batch-check", DISK] {
            for unordered in [false, true] {
                let mut args = vec!["cat-file", "--batch-all-objects", format];
                if unordered {
                    args.push("--unordered");
                }
                // `--unordered` promises each object once, in no order.
                let rows = |bytes: &[u8]| -> Vec<Vec<u8>> {
                    let mut rows: Vec<_> =
                        bytes.split(|&b| b == b'\n').map(<[u8]>::to_vec).collect();
                    if unordered {
                        rows.sort();
                    }
                    rows
                };
                let truth = rows(&git(root, &args)?.stdout);
                let clean = run_within(ours(root).args(&args), DEADLINE)?;
                assert!(clean.status.success(), "{hash} {args:?}: {clean:?}");
                assert_eq!(rows(&clean.stdout), truth, "{hash} {args:?}");
                for (name, path, bytes) in &cases {
                    let case = format!("{hash} {args:?} {name}");
                    let original = fs::read(path)?;
                    replace(path, bytes)?;
                    let output = run_within(ours(root).args(&args), DEADLINE);
                    let theirs = git_command(root).args(&args).output();
                    replace(path, &original)?;
                    let (output, theirs) = (output?, theirs?);
                    let outcome = if !output.status.success() {
                        assert!(refused(&output), "{case}: {:?}", output.status);
                        "refused"
                    } else if rows(&output.stdout) == truth {
                        "undamaged listing"
                    } else if theirs.status.success()
                        && rows(&theirs.stdout) == rows(&output.stdout)
                    {
                        "git's listing"
                    } else {
                        // One more reading is known. A delta's size is the
                        // start of its compressed stream. On a delta of a
                        // few bytes C Git's read of it reaches the stream's
                        // own checksum ("incorrect data check") and it
                        // lists the object as missing. rgit stops at the
                        // size, as it has since before this scan, and
                        // lists what it read.
                        let (ours, git) = (rows(&output.stdout), rows(&theirs.stdout));
                        assert!(
                            theirs.status.success()
                                && name.contains("stream-")
                                && ours.len() == truth.len()
                                && git.len() == truth.len(),
                            "{case}: a listing that is neither the undamaged one nor Git's\n\
                             rgit: {}\ngit ({:?}): {}",
                            String::from_utf8_lossy(&output.stdout),
                            theirs.status,
                            String::from_utf8_lossy(&theirs.stdout)
                        );
                        for ((ours, git), truth) in ours.iter().zip(&git).zip(&truth) {
                            if ours != git {
                                // The same object, its type intact.
                                let mut fields = truth.split(|&b| b == b' ');
                                let id = fields.next().unwrap_or_default();
                                let kind = fields.next().unwrap_or_default();
                                assert_eq!(git, &[id, &b"missing"[..]].join(&b' '), "{case}");
                                assert!(
                                    ours.starts_with(&[id, kind, &b""[..]].join(&b' ')),
                                    "{case}"
                                );
                            }
                        }
                        "a size git calls missing"
                    };
                    *outcomes.entry(outcome).or_insert(0usize) += 1;
                }
            }
        }
    }
    eprintln!("header scan under damage: {outcomes:?}");
    // Type, base and frame damage is refused; the sweep is not all one way.
    assert!(
        outcomes.get("refused").copied().unwrap_or(0) >= 100,
        "{outcomes:?}"
    );
    // At most one edit of one short delta, per hash, format and order.
    let short = outcomes
        .get("a size git calls missing")
        .copied()
        .unwrap_or(0);
    assert!(short <= 8, "{outcomes:?}");
    Ok(())
}

/// An unordered scan lists the loose objects, then each pack. When a
/// record of the pack is damaged the scan is refused, and the objects it
/// listed before that record are on standard output, as C Git has printed
/// them before it dies.
///
/// Catches: rows formatted before the failure that never reach the output.
#[test]
fn header_scan_prints_the_rows_before_a_damaged_record() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        quiet(root)?;
        fs::write(root.join("packed"), numbered(20, 0))?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "packed"])?;
        git(root, &["repack", "-qad"])?;
        fs::write(root.join("loose"), b"one loose object\n")?;
        git(root, &["add", "loose"])?;
        let blob = String::from_utf8(git(root, &["rev-parse", ":loose"])?.stdout)?;
        let row = format!("{} blob 17\n", blob.trim());
        let args = [
            "cat-file",
            "--batch-all-objects",
            "--batch-check",
            "--unordered",
        ];
        let clean = run_within(ours(root).args(args), DEADLINE)?;
        assert!(clean.status.success(), "{hash}: {clean:?}");
        assert!(
            clean.stdout.starts_with(row.as_bytes()),
            "{hash}: {clean:?}"
        );

        // The first record starts after the 12-byte header. Entry kind 5
        // is reserved, so no reader accepts the record.
        let pack = packs(root)?.pop().ok_or("pack")?;
        let mut damaged = fs::read(&pack)?;
        damaged[12] = (damaged[12] & 0x8f) | 0x50;
        replace(&pack, &damaged)?;
        let output = run_within(ours(root).args(args), DEADLINE)?;
        assert!(refused(&output), "{hash}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            row,
            "{hash}: {}",
            stderr(&output)
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Damaged commit-graphs
// ---------------------------------------------------------------------

/// Chunk spans of a commit-graph file, by the public format: an 8-byte
/// header, a table of 12-byte rows and a terminating row.
fn chunks(graph: &[u8]) -> Result<BTreeMap<String, (usize, usize)>> {
    let count = usize::from(graph[6]);
    let row = |index: usize| -> Result<(String, usize)> {
        let at = 8 + 12 * index;
        let id = String::from_utf8(graph[at..at + 4].to_vec())?;
        let offset = u64::from_be_bytes(graph[at + 4..at + 12].try_into()?);
        Ok((id, offset as usize))
    };
    let mut spans = BTreeMap::new();
    for index in 0..count {
        let ((id, start), (_, end)) = (row(index)?, row(index + 1)?);
        spans.insert(id, (start, end));
    }
    Ok(spans)
}

fn import(root: &Path, stream: &str) -> Result {
    let imported = crate::wave6_support::pipe(
        git_command(root).args(["fast-import", "--quiet"]),
        stream.as_bytes(),
    )?;
    assert!(imported.status.success(), "{imported:?}");
    Ok(())
}

fn commit(stream: &mut String, branch: &str, mark: usize, time: i64, parents: &[usize]) -> Result {
    let message = mark.to_string();
    writeln!(
        stream,
        "commit refs/heads/{branch}\nmark :{mark}\ncommitter A <a@a> {time} +0000\ndata {}\n{message}",
        message.len()
    )?;
    for (nth, parent) in parents.iter().enumerate() {
        let edge = if nth == 0 { "from" } else { "merge" };
        writeln!(stream, "{edge} :{parent}")?;
    }
    writeln!(
        stream,
        "M 100644 inline f{}\ndata {}\n{message}\n",
        mark % 5,
        message.len()
    )?;
    Ok(())
}

/// Commits `c1..=cN`, each on up to three recent ones, with dates that
/// often run backwards, so that merges cross and generations matter.
fn tangled(root: &Path, hash: &str, seed: u64, commits: usize) -> Result {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    quiet(root)?;
    let mut random = Lcg(seed);
    let mut stream = String::new();
    for mark in 1..=commits {
        let wanted = if mark == 1 {
            0
        } else {
            [1, 1, 1, 2, 2, 3][random.below(6)]
        };
        let mut parents = Vec::new();
        for _ in 0..wanted {
            let parent = mark - 1 - random.below((mark - 1).min(9));
            if !parents.contains(&parent) {
                parents.push(parent);
            }
        }
        let time = 1_700_000_000 + 40 * mark as i64 - 7 * random.below(23) as i64;
        commit(&mut stream, &format!("c{mark}"), mark, time, &parents)?;
    }
    import(root, &stream)
}

fn text(root: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(git(root, args)?.stdout)?)
}

/// How much the amended ADR 0002 promises about one edit of the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Promise {
    /// Checked before or during the walk: the object answer or a refusal.
    Checked,
    /// A tip row that disagrees with its commit. A walk that enters the
    /// file there compares the two: the object answer or a refusal.
    Entry,
    /// A trailer-only edit of a single file changes no answer.
    Unnoticed,
    /// A reported merge base is compared with its commit. Other queries
    /// pass the row as an interior one.
    Answer,
    /// An interior row is passed as stored, as C Git passes it.
    Passed,
}

struct Queries {
    args: Vec<Vec<String>>,
    truth: Vec<Vec<u8>>,
}

impl Queries {
    /// The object answers: C Git with the commit-graph switched off.
    fn new(root: &Path, args: Vec<Vec<String>>) -> Result<Self> {
        let mut truth = Vec::new();
        for query in &args {
            let output = git_command(root)
                .args(["-c", "core.commitGraph=false"])
                .args(query)
                .output()?;
            assert!(output.status.success(), "{query:?}: {output:?}");
            truth.push(output.stdout);
        }
        Ok(Self { args, truth })
    }

    /// Run every query against the files as they are now and hold rgit to
    /// `promise`. Returns how each query ended.
    fn judge(&self, root: &Path, promise: Promise, case: &str) -> Result<Vec<&'static str>> {
        let mut outcomes = Vec::new();
        for (query, truth) in self.args.iter().zip(&self.truth) {
            let case = format!("{case}: {query:?}");
            // A hang is a failure of its own: the deadline kills the child.
            let output = run_within(ours(root).args(query), DEADLINE)
                .map_err(|error| format!("{case}: {error}"))?;
            let merge_base = query[0] == "merge-base";
            let outcome = if !output.status.success() {
                assert!(refused(&output), "{case}: {output:?}");
                assert_ne!(promise, Promise::Unnoticed, "{case}: {output:?}");
                "refused"
            } else if output.stdout == *truth {
                "object answer"
            } else {
                // Only a passed row may change an answer, and a merge base
                // only to the one C Git draws from the same file.
                let passed =
                    promise == Promise::Passed || (promise == Promise::Answer && !merge_base);
                assert!(
                    passed,
                    "{case}: {promise:?} but neither a refusal nor the object answer\n{}",
                    String::from_utf8_lossy(&output.stdout)
                );
                if merge_base {
                    let theirs = git_command(root).args(query).output()?;
                    assert!(
                        theirs.status.success() && theirs.stdout == output.stdout,
                        "{case}: a merge base that neither the objects nor Git's reading \
                         of the file give\nrgit: {}\ngit: {theirs:?}",
                        String::from_utf8_lossy(&output.stdout)
                    );
                }
                // Whatever the file implies, the output is still a listing.
                for line in output.stdout.split(|&b| b == b'\n') {
                    let listing = |b: &u8| b.is_ascii_hexdigit() || b" \t<>".contains(b);
                    assert!(line.iter().all(listing), "{case}");
                }
                "the file's answer"
            };
            outcomes.push(outcome);
        }
        Ok(outcomes)
    }
}

/// One damaged byte, or a truncation, in a commit-graph that merge-base,
/// rev-list and a ranged log walk. C Git without the commit-graph gives the
/// object answer. Each edit is held to the clause of the amended ADR 0002
/// that covers it:
///
/// - "Check the header, object format, chunk spans and sizes, monotone
///   fanout and total ... before the walk": header, chunk table, fanout,
///   truncation and trailing bytes end in the object answer or a refusal.
/// - "Validate the topological level and ... the corrected date against the
///   immediate parents before using a generation": a generation edit in any
///   row, and a parent position that leaves the file, likewise.
/// - "Compare a row with its commit object where a walk enters the file: at
///   each covered tip": parents, tree and date of both tips, likewise, for
///   merge-base, log, the listings and the left-right count of a symmetric
///   range. This sweep found the symmetric listing and the plain
///   `rev-list --count` taking their tips as stored and printing a wrong
///   count.
/// - "Read each commit that the answer names ... compare the row of a merge
///   base": edits of the base's row never change a merge base.
/// - "A single-file trailer mismatch alone no longer invalidates a query":
///   every query still succeeds with the object answer.
/// - "Pass every other row as stored": an interior edit that survives the
///   generation check may give the answer the file implies. A merge base
///   is then the one C Git gives from the same file.
///
/// No case may panic, hang or print anything that is not a listing.
///
/// Catches: trusting a tip or an answer row, using a generation before its
/// recurrence is checked, indexing with an unchecked parent position, and
/// treating a trailer-only edit as fatal.
fn graph_damage_sweep(
    hash: &str,
    seed: u64,
    generation: &str,
) -> Result<BTreeMap<(Promise, &'static str), usize>> {
    let mut tally: BTreeMap<(Promise, &'static str), usize> = BTreeMap::new();
    const COMMITS: usize = 60;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    tangled(root, hash, seed, COMMITS)?;
    git(
        root,
        &["config", "commitGraph.generationVersion", generation],
    )?;
    git(
        root,
        &["commit-graph", "write", "--reachable", "--changed-paths"],
    )?;
    let path = root.join(".git/objects/info/commit-graph");
    let good = fs::read(&path)?;
    let spans = chunks(&good)?;
    let width = if hash == "sha1" { 20 } else { 32 };
    let (names, data) = (spans["OIDL"].0, spans["CDAT"].0);
    assert_eq!((spans["OIDL"].1 - names) / width, COMMITS, "{hash}");

    // Two tips with history of their own above a base that is neither.
    let ids = |args: &[&str]| -> Result<Vec<String>> {
        Ok(text(root, args)?.lines().map(str::to_owned).collect())
    };
    let mut all = ids(&["rev-list", "--all"])?;
    all.sort();
    let row = |id: &str| all.iter().position(|other| other == id).ok_or("row");
    let left = format!("c{COMMITS}");
    let mut found = None;
    for other in (20..COMMITS - 2).rev() {
        let right = format!("c{other}");
        let base = ids(&["merge-base", &left, &right])?.remove(0);
        let exclude = format!("^{base}");
        let tips = ids(&["rev-parse", &left, &right])?;
        let inner: Vec<String> = ids(&["rev-list", &left, &right, &exclude])?
            .into_iter()
            .filter(|id| !tips.contains(id))
            .collect();
        if inner.len() >= 6 && !tips.contains(&base) {
            found = Some((right, tips, base, inner[inner.len() / 2].clone()));
            break;
        }
    }
    let (right, tips, base, interior) = found.ok_or("no usable pair in this seed")?;
    let queries = Queries::new(
        root,
        [
            vec!["merge-base", "--all", &left, &right],
            vec!["rev-list", "--topo-order", &left],
            vec![
                "rev-list",
                "--count",
                "--left-right",
                &format!("{left}...{right}"),
            ],
            vec!["log", "--format=%H %P", &format!("{right}..{left}")],
            vec!["rev-list", "--max-count=5", &left, "--", "f1"],
            vec!["rev-list", "--count", &format!("{right}..{left}")],
        ]
        .into_iter()
        .map(|query| query.into_iter().map(str::to_owned).collect())
        .collect(),
    )?;
    // The undamaged file first: every query gives the object answer.
    for outcome in queries.judge(root, Promise::Unnoticed, "undamaged")? {
        assert_eq!(outcome, "object answer", "{hash}");
    }

    let mut cases: Vec<(String, Promise, Vec<u8>)> = Vec::new();
    let mut flip = |name: String, promise: Promise, at: usize, mask: u8| {
        cases.push((name, promise, flipped(&good, at, mask)));
    };
    for (label, id, edges) in [
        ("left tip", &tips[0], Promise::Entry),
        ("right tip", &tips[1], Promise::Entry),
        ("merge base", &base, Promise::Answer),
        ("interior", &interior, Promise::Passed),
    ] {
        let record = data + row(id)? * (width + 16);
        for (field, offset, mask, promise) in [
            ("tree", 3, 0x01, edges),
            ("first parent", width + 3, 0x01, edges),
            // Far outside the file's rows.
            ("first parent out of range", width, 0x20, Promise::Checked),
            ("second parent", width + 7, 0x01, edges),
            ("generation", width + 9, 0x10, Promise::Checked),
            ("date", width + 15, 0x40, edges),
        ] {
            flip(format!("{label} {field}"), promise, record + offset, mask);
        }
        // An unknown name is an uncovered commit, read from objects.
        flip(
            format!("{label} name"),
            Promise::Checked,
            names + row(id)? * width + width - 1,
            0x01,
        );
        if let Some(&(dates, _)) = spans.get("GDA2") {
            flip(
                format!("{label} corrected date"),
                Promise::Checked,
                dates + row(id)? * 4 + 2,
                0x10,
            );
        }
    }
    for (name, at) in [
        ("signature", 0),
        ("version", 4),
        ("hash version", 5),
        ("chunk count", 6),
        ("base count", 7),
        ("first chunk offset", 8 + 11),
        ("second chunk id", 8 + 12),
        ("fanout start", spans["OIDF"].0 + 3),
        ("fanout total", spans["OIDF"].1 - 1),
    ] {
        flip(name.into(), Promise::Checked, at, 0x01);
    }
    flip("trailer".into(), Promise::Unnoticed, good.len() - 1, 0x01);
    for name in ["BIDX", "BDAT", "EDGE"] {
        if let Some(&(start, end)) = spans.get(name) {
            flip(format!("{name} start"), Promise::Passed, start + 3, 0x01);
            flip(
                format!("{name} middle"),
                Promise::Passed,
                (start + end) / 2,
                0x10,
            );
        }
    }
    for cut in [
        good.len() - 1,
        good.len() - width,
        data + 5 * (width + 16) + 7,
        data,
        4096,
        8 + 12 * 3,
        0,
    ] {
        cases.push((
            format!("truncated at {cut}"),
            Promise::Checked,
            good[..cut].to_vec(),
        ));
    }
    let mut longer = good.clone();
    longer.extend_from_slice(&[0; 64]);
    cases.push(("trailing bytes".into(), Promise::Checked, longer));

    for (name, promise, bytes) in &cases {
        replace(&path, bytes)?;
        let case = format!("{hash} v{generation} seed {seed}: {name}");
        for outcome in queries.judge(root, *promise, &case)? {
            *tally.entry((*promise, outcome)).or_insert(0) += 1;
        }
    }
    replace(&path, &good)?;
    eprintln!(
        "commit-graph damage, {hash} v{generation} seed {seed}, by promise and outcome: {tally:?}"
    );
    // The sweep reaches both ends of each checked promise.
    let count = |promise, outcome| tally.get(&(promise, outcome)).copied().unwrap_or(0);
    assert!(count(Promise::Checked, "object answer") >= 100, "{tally:?}");
    assert!(count(Promise::Checked, "refused") >= 1, "{tally:?}");
    // Untrue tip rows are caught by every query.
    assert!(count(Promise::Entry, "object answer") >= 30, "{tally:?}");
    assert_eq!(count(Promise::Entry, "the file's answer"), 0, "{tally:?}");
    Ok(tally)
}

/// See [`graph_damage_sweep`]: SHA-1 with corrected commit dates.
#[test]
fn commit_graph_damage_ends_in_the_object_answer_a_refusal_or_gits_reading() -> Result {
    graph_damage_sweep("sha1", 7, "2").map(drop)
}

/// See [`graph_damage_sweep`]: SHA-256 with corrected commit dates.
#[test]
fn commit_graph_damage_ends_in_the_object_answer_a_refusal_or_gits_reading_sha256() -> Result {
    graph_damage_sweep("sha256", 23, "2").map(drop)
}

/// See [`graph_damage_sweep`]: topological levels alone.
#[test]
fn commit_graph_damage_ends_in_the_object_answer_a_refusal_or_gits_reading_levels() -> Result {
    graph_damage_sweep("sha1", 11, "1").map(drop)
}

/// The same promises on a file of several hundred KiB, which no reader
/// holds in one page, and on a split chain. Two branches of 300 commits
/// stand on a stem of 3,900, and the rows a walk visits sort anywhere in
/// the file.
///
/// ADR 0002: "Read immutable private pages on demand" and "Propagate
/// physical read errors" must not weaken "Check ... chunk spans and sizes
/// ... before the walk" or the generation recurrence. A file cut at a page
/// boundary, inside a record or inside the last chunk, a generation edit in
/// rows far apart, a broken BASE link and a chain that names a missing
/// layer all end in the object answer or a refusal.
///
/// Catches: reading a short page as zeroes, skipping the span check for
/// chunks that start beyond the first page, and skipping the recurrence
/// check on rows served from a later page.
fn paged_graph_damage(hash: &str, split: bool) -> Result {
    let mut tally: BTreeMap<&'static str, usize> = BTreeMap::new();
    // A long stem keeps the file large. Short branches keep an object
    // walk, which most of these cases end in, short.
    const STEM: usize = 3_900;
    const BRANCH: usize = 300;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    quiet(root)?;
    let mut stream = String::new();
    for mark in 1..=STEM {
        let parents = if mark == 1 { vec![] } else { vec![mark - 1] };
        commit(
            &mut stream,
            "stem",
            mark,
            1_700_000_000 + mark as i64,
            &parents,
        )?;
    }
    import(root, &stream)?;
    if split {
        git(root, &["commit-graph", "write", "--reachable", "--split"])?;
    }
    let mut stream = String::new();
    for (side, branch) in ["left", "right"].into_iter().enumerate() {
        for nth in 1..=BRANCH {
            let mark = STEM + side * BRANCH + nth;
            let parent = if nth == 1 { STEM } else { mark - 1 };
            let time = 1_700_000_000 + (STEM + 2 * nth + side) as i64;
            commit(&mut stream, branch, mark, time, &[parent])?;
        }
    }
    // The marks of the first import are gone: name the stem's tip.
    let stream = stream.replace(&format!("from :{STEM}\n"), "from refs/heads/stem^0\n");
    import(root, &stream)?;
    let (left, right) = ("left".to_owned(), "right".to_owned());
    let info = root.join(".git/objects/info");
    let path = if split {
        git(
            root,
            &["commit-graph", "write", "--reachable", "--split=no-merge"],
        )?;
        let layers = fs::read_to_string(info.join("commit-graphs/commit-graph-chain"))?;
        let layers: Vec<&str> = layers.lines().collect();
        assert_eq!(layers.len(), 2, "{layers:?}");
        info.join(format!("commit-graphs/graph-{}.graph", layers[1]))
    } else {
        git(root, &["commit-graph", "write", "--reachable"])?;
        info.join("commit-graph")
    };
    let good = fs::read(&path)?;
    let spans = chunks(&good)?;
    let width = if hash == "sha1" { 20 } else { 32 };
    let (data, rows) = (
        spans["CDAT"].0,
        (spans["CDAT"].1 - spans["CDAT"].0) / (width + 16),
    );
    if !split {
        assert!(good.len() > 256 * 1024 + 4096, "{hash}: {}", good.len());
    }

    let queries = Queries::new(
        root,
        [
            vec!["merge-base", &left, &right],
            vec![
                "rev-list",
                "--count",
                "--left-right",
                &format!("{left}...{right}"),
            ],
            vec!["log", "-n", "3", "--format=%H", &format!("{right}..{left}")],
        ]
        .into_iter()
        .map(|query| query.into_iter().map(str::to_owned).collect())
        .collect(),
    )?;
    for outcome in queries.judge(root, Promise::Unnoticed, "undamaged")? {
        assert_eq!(outcome, "object answer", "{hash} split={split}");
    }

    let mut cases: Vec<(String, PathBuf, Vec<u8>)> = Vec::new();
    // Whatever the page and group sizes are, some of these cuts fall on
    // a boundary, some inside a record and some inside the last chunk.
    let mut cuts = vec![good.len() - 1, data + 7 * (width + 16) + 5];
    cuts.extend(
        [1 << 12, 1 << 16, 1 << 18]
            .into_iter()
            .filter(|&cut| cut < good.len()),
    );
    for cut in cuts {
        cases.push((
            format!("truncated at {cut}"),
            path.clone(),
            good[..cut].to_vec(),
        ));
    }
    // Rows that the walks visit, wherever their names sort in the file.
    for name in ["left~3", "right~280", "stem"] {
        let id = text(root, &["rev-parse", name])?;
        let id: Vec<u8> = (0..width)
            .map(|at| u8::from_str_radix(&id[2 * at..2 * at + 2], 16))
            .collect::<std::result::Result<_, _>>()?;
        let names = &good[spans["OIDL"].0..spans["OIDL"].1];
        // The stem's tip is a row of the base layer, not of this one.
        let Some(nth) = names.chunks_exact(width).position(|row| row == id) else {
            assert!(split && name == "stem", "{hash} {name}");
            continue;
        };
        assert!(nth < rows);
        let record = data + nth * (width + 16);
        cases.push((
            format!("generation of {name}, row {nth}"),
            path.clone(),
            flipped(&good, record + width + 9, 0x10),
        ));
        cases.push((
            format!("parent of {name}, row {nth}, out of range"),
            path.clone(),
            flipped(&good, record + width, 0x20),
        ));
    }
    if split {
        let (base, _) = spans["BASE"];
        cases.push((
            "base link".into(),
            path.clone(),
            flipped(&good, base + 5, 0x01),
        ));
        let chain = info.join("commit-graphs/commit-graph-chain");
        let listed = fs::read(&chain)?;
        // The first layer's name, changed to one that no file has.
        let digit = if listed[0] == b'0' { b'1' } else { b'0' };
        let mut missing = listed.clone();
        missing[0] = digit;
        cases.push(("chain names a missing layer".into(), chain.clone(), missing));
        cases.push((
            "chain cut inside a name".into(),
            chain.clone(),
            listed[..listed.len() - 9].to_vec(),
        ));
    }

    for (name, file, bytes) in &cases {
        let original = fs::read(file)?;
        replace(file, bytes)?;
        let case = format!("{hash} split={split}: {name}");
        let outcomes = queries.judge(root, Promise::Checked, &case);
        replace(file, &original)?;
        for outcome in outcomes? {
            *tally.entry(outcome).or_insert(0) += 1;
        }
    }
    eprintln!("commit-graph damage across pages and layers, {hash} split={split}: {tally:?}");
    // Either ending keeps the promise. The object answers show that the
    // walks still ran on what was left.
    let answered = tally.get("object answer").copied().unwrap_or(0);
    assert!(answered >= 15, "{tally:?}");
    Ok(())
}

/// See [`paged_graph_damage`].
#[test]
fn commit_graph_damage_across_pages_is_checked_before_the_walk() -> Result {
    paged_graph_damage("sha1", false)
}

/// See [`paged_graph_damage`].
#[test]
fn commit_graph_damage_across_pages_is_checked_before_the_walk_sha256() -> Result {
    paged_graph_damage("sha256", false)
}

/// See [`paged_graph_damage`].
#[test]
fn commit_graph_damage_across_layers_is_checked_before_the_walk() -> Result {
    paged_graph_damage("sha1", true)
}
