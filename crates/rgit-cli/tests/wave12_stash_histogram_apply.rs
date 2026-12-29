//! Wave 12. `diff --histogram` on repetitive files (PWR-1128), `stash push`
//! on a worktree where almost nothing changed (PWR-1125), and
//! `apply --cached` under `GIT_INDEX_FILE` (PWR-1130). C Git on the same or
//! a twin fixture is the oracle.
use crate::support::{Result, git, git_command, same};
use std::{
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
    Ok(())
}

fn passed(output: Output) -> Result<Output> {
    assert!(output.status.success(), "{output:?}");
    Ok(output)
}

fn text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Lock files below `dir`, with their bytes.
fn locks(dir: &Path) -> Result<Vec<(PathBuf, Vec<u8>)>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            found.extend(locks(&path)?);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "lock")
        {
            found.push((path.clone(), fs::read(&path)?));
        }
    }
    found.sort();
    Ok(found)
}

// ---------------------------------------------------------------------
// PWR-1128: histogram
// ---------------------------------------------------------------------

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

fn numbered(names: &[usize]) -> String {
    names.iter().fold(String::new(), |mut text, name| {
        let _ = writeln!(text, "L{name}");
        text
    })
}

/// The pair minimized from Linux merge diffs: rare old lines between copies
/// of a common one.
fn minimized() -> (String, String) {
    let old: Vec<usize> = (1..=13).flat_map(|rare| [0, rare]).chain([14, 0]).collect();
    let new: Vec<usize> = std::iter::repeat_n(0, 16)
        .chain([15, 13, 16, 0, 0, 17, 14])
        .collect();
    (numbered(&old), numbered(&new))
}

/// Two commits whose diff has the minimized pair, the same shape at several
/// sizes, nested anchors and seeded edits of repetitive files.
fn histogram_history(root: &Path, hash: &str) -> Result {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    quiet(root)?;
    let mut pairs = vec![minimized()];
    for rare in [40, 200, 900] {
        let old: Vec<usize> = (1..=rare)
            .flat_map(|line| [0, line])
            .chain([rare + 1, 0])
            .collect();
        let new: Vec<usize> = std::iter::repeat_n(0, rare + 3)
            .chain([rare + 2, rare, rare + 3, 0, 0, rare + 4, rare + 1])
            .collect();
        pairs.push((numbered(&old), numbered(&new)));
    }
    let (mut old, mut new) = (String::new(), String::new());
    for level in 0..120 {
        writeln!(old, "anchor {level}\nold only {level}\ncommon\ncommon")?;
        writeln!(new, "common\nanchor {level}\ncommon\nnew only {level}")?;
    }
    pairs.push((old, new));
    let mut random = Lcg(0x57a5_c110 ^ hash.len() as u64);
    for case in 0..60 {
        let alphabet = [2, 4, 7, 30][case % 4];
        let length = [20, 90, 300][case % 3];
        let old: Vec<usize> = (0..length).map(|_| random.below(alphabet)).collect();
        let mut new = old.clone();
        for _ in 0..1 + random.below(length / 5 + 1) {
            let at = random.below(new.len() + 1);
            match random.below(3) {
                0 if at < new.len() => {
                    new.remove(at);
                }
                1 => new.insert(at, 500 + random.below(40)),
                _ => {
                    let from = random.below(new.len());
                    let take = (1 + random.below(9)).min(new.len() - from);
                    let block: Vec<usize> = new.drain(from..from + take).collect();
                    let to = random.below(new.len() + 1);
                    new.splice(to..to, block);
                }
            }
        }
        pairs.push((numbered(&old), numbered(&new)));
    }
    for (number, (old, _)) in pairs.iter().enumerate() {
        fs::write(root.join(format!("f{number:03}")), old)?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "old"])?;
    for (number, (_, new)) in pairs.iter().enumerate() {
        fs::write(root.join(format!("f{number:03}")), new)?;
    }
    git(root, &["commit", "-qam", "new"])?;
    Ok(())
}

#[test]
fn histogram_output_matches_git_across_commands_and_other_algorithms_keep_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        histogram_history(root, hash)?;
        for args in [
            &["diff", "--diff-algorithm=histogram", "HEAD~", "HEAD"][..],
            &["diff", "--histogram", "-U0", "HEAD~", "HEAD"],
            &[
                "diff",
                "--histogram",
                "-U7",
                "--stat",
                "-p",
                "HEAD~",
                "HEAD",
            ],
            &["diff", "--histogram", "-R", "HEAD~", "HEAD"],
            &["diff", "--histogram", "--numstat", "HEAD~", "HEAD"],
            &["diff", "--histogram", "-w", "HEAD~", "HEAD"],
            &["-c", "diff.algorithm=histogram", "diff", "HEAD~", "HEAD"],
            &[
                "-c",
                "diff.algorithm=histogram",
                "show",
                "--format=",
                "HEAD",
            ],
            &["diff", "--patience", "HEAD~", "HEAD"],
            &["diff", "--diff-algorithm=myers", "HEAD~", "HEAD"],
            &["diff", "--minimal", "HEAD~", "HEAD"],
            &["diff", "--anchored=L3", "HEAD~", "HEAD"],
        ] {
            same(root, args)?;
        }
        // The worktree route reads the same files from disk.
        git(root, &["reset", "-q", "--soft", "HEAD~"])?;
        git(root, &["reset", "-q"])?;
        same(root, &["diff", "--histogram"])?;
    }
    Ok(())
}

#[test]
fn histogram_no_index_matches_git_on_the_minimized_pair() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let (old, new) = minimized();
    fs::write(root.join("a"), old)?;
    fs::write(root.join("b"), new)?;
    for algorithm in ["histogram", "patience", "myers", "minimal"] {
        let flag = format!("--diff-algorithm={algorithm}");
        let expected = git_command(root)
            .args(["diff", "--no-index", &flag, "a", "b"])
            .output()?;
        let actual = ours(root)
            .args(["diff", "--no-index", &flag, "a", "b"])
            .output()?;
        assert_eq!(expected.status.code(), Some(1));
        assert_eq!(actual.status.code(), Some(1), "{algorithm}");
        assert_eq!(actual.stdout, expected.stdout, "{algorithm}");
    }
    Ok(())
}

// ---------------------------------------------------------------------
// PWR-1125: stash push
// ---------------------------------------------------------------------

const STASH_IDS: [&str; 5] = [
    "rev-parse",
    "refs/stash",
    "refs/stash^{tree}",
    "refs/stash^2",
    "refs/stash^3",
];

/// A committed tree of `files` files, three tracked edits and one
/// untracked file. With `objects`, enough unrelated packed objects that
/// Git abbreviates object names to more than seven characters.
fn stash_fixture(root: &Path, hash: &str, files: usize, objects: usize) -> Result {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    quiet(root)?;
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    for number in 0..files {
        let dir = root.join(format!("d{}", number % 5));
        fs::create_dir_all(&dir)?;
        fs::write(
            dir.join(format!("f{number:04}")),
            format!("file {number}\n"),
        )?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base subject"])?;
    if objects > 0 {
        let mut stream = Vec::new();
        for number in 0..objects {
            let data = format!("unrelated blob {number}\n");
            stream.extend_from_slice(format!("blob\ndata {}\n{data}\n", data.len()).as_bytes());
        }
        let imported = crate::wave6_support::pipe(
            git_command(root).args(["fast-import", "--quiet"]),
            &stream,
        )?;
        assert!(imported.status.success(), "{imported:?}");
    }
    fs::write(root.join("d0/f0000"), b"a longer replacement\n")?;
    fs::write(root.join("d1/f0001"), b"FILE 1\n")?;
    fs::remove_file(root.join("d2/f0002"))?;
    fs::create_dir_all(root.join("new/dir"))?;
    fs::write(root.join("new/dir/untracked"), b"new\n")?;
    Ok(())
}

fn worktree_is_dirty(root: &Path) -> Result {
    assert_eq!(fs::read(root.join("d0/f0000"))?, b"a longer replacement\n");
    assert_eq!(fs::read(root.join("d1/f0001"))?, b"FILE 1\n");
    assert!(!root.join("d2/f0002").exists());
    assert_eq!(fs::read(root.join("new/dir/untracked"))?, b"new\n");
    Ok(())
}

const STATUS: [&str; 3] = ["status", "--porcelain", "--untracked-files=all"];

/// The index and untracked commits name their base with Git's automatic
/// abbreviation, which grows with the object count. A fixed seven
/// characters gave every commit of a large repository's stash another ID.
#[test]
fn stash_push_untracked_writes_the_commits_git_writes_in_a_large_object_store() -> Result {
    for hash in ["sha1", "sha256"] {
        for message in [Some("w12"), None] {
            let (ours_dir, oracle) = (tempfile::tempdir()?, tempfile::tempdir()?);
            let (root, other) = (ours_dir.path(), oracle.path());
            stash_fixture(root, hash, 60, 20_000)?;
            stash_fixture(other, hash, 60, 20_000)?;
            let short = git(root, &["rev-parse", "--short", "HEAD"])?.stdout;
            assert!(short.trim_ascii().len() > 7, "fixture too small: {short:?}");

            let mut args = vec!["stash", "push", "-u"];
            if let Some(message) = message {
                args.extend(["-m", message]);
            }
            let expected = passed(git_command(other).args(&args).output()?)?;
            let actual = passed(ours(root).args(&args).output()?)?;
            assert_eq!(actual.stdout, expected.stdout);
            assert_eq!(
                git(root, &STASH_IDS)?.stdout,
                git(other, &STASH_IDS)?.stdout,
                "{hash} {message:?}"
            );
            for args in [
                &["stash", "list"][..],
                &["log", "-1", "--format=%B", "refs/stash^2"],
                &["log", "-1", "--format=%B", "refs/stash^3"],
                &STATUS,
            ] {
                assert_eq!(git(root, args)?.stdout, git(other, args)?.stdout);
            }
            assert!(git(root, &STATUS)?.stdout.is_empty());
            git(root, &["fsck", "--strict", "--no-dangling"])?;

            // Each tool restores what the other saved.
            passed(git_command(root).args(["stash", "pop"]).output()?)?;
            passed(ours(other).args(["stash", "pop"]).output()?)?;
            for path in [root, other] {
                worktree_is_dirty(path)?;
                assert!(git(path, &["stash", "list"])?.stdout.is_empty());
            }
            assert_eq!(git(root, &STATUS)?.stdout, git(other, &STATUS)?.stdout);

            // And `apply` keeps the entry.
            passed(ours(root).args(&args).output()?)?;
            passed(git_command(root).args(["reset", "-q", "--hard"]).output()?)?;
            passed(ours(root).args(["stash", "apply"]).output()?)?;
            worktree_is_dirty(root)?;
            assert_eq!(
                git(root, &["stash", "list"])?
                    .stdout
                    .split(|&b| b == b'\n')
                    .count(),
                2
            );
        }
    }
    Ok(())
}

/// A crash at each cut of the save leaves a repository that Git accepts,
/// with the changes either still in the worktree or in the saved entry.
/// The entry, once saved, is the one Git would have written.
#[cfg(debug_assertions)]
#[test]
fn stash_push_untracked_crash_cuts_keep_the_changes_and_recover() -> Result {
    use crate::lifecycle_support::crash::crash;
    for hash in ["sha1", "sha256"] {
        let oracle = tempfile::tempdir()?;
        let other = oracle.path();
        stash_fixture(other, hash, 40, 0)?;
        git(other, &["stash", "push", "-u", "-m", "w12"])?;
        let expected = git(other, &STASH_IDS)?.stdout;
        for cut in [
            "stash.before-save",
            "stash.after-save",
            "stash.after-worktree",
        ] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            stash_fixture(root, hash, 40, 0)?;
            let index = fs::read(root.join(".git/index"))?;
            crash(root, &["stash", "push", "-u", "-m", "w12"], cut)?;
            git(root, &["fsck", "--strict", "--no-dangling"])?;
            // The index is published last, after every cut.
            assert_eq!(fs::read(root.join(".git/index"))?, index, "{cut}");
            let saved = cut != "stash.before-save";
            assert_eq!(
                !git(root, &["stash", "list"])?.stdout.is_empty(),
                saved,
                "{cut}"
            );
            if saved {
                assert_eq!(git(root, &STASH_IDS)?.stdout, expected, "{hash} {cut}");
            }
            if cut == "stash.after-worktree" {
                assert_eq!(fs::read(root.join("d0/f0000"))?, b"file 0\n");
                assert!(!root.join("new/dir/untracked").exists());
            } else {
                worktree_is_dirty(root)?;
            }
            // Recover with the other implementation.
            if cut == "stash.before-save" {
                passed(
                    ours(root)
                        .args(["stash", "push", "-u", "-m", "w12"])
                        .output()?,
                )?;
                assert_eq!(git(root, &STASH_IDS)?.stdout, expected, "{hash} {cut}");
            } else {
                git(root, &["reset", "-q", "--hard"])?;
                git(root, &["clean", "-qfd"])?;
            }
            git(root, &["stash", "pop"])?;
            worktree_is_dirty(root)?;
            assert!(git(root, &["stash", "list"])?.stdout.is_empty());
            git(root, &["fsck", "--strict", "--no-dangling"])?;
        }
    }
    Ok(())
}

/// A file that the save settled by its stat data and that changes before
/// the entry is published must stop the save. Nothing is saved and nothing
/// in the worktree is replaced.
#[cfg(debug_assertions)]
#[test]
fn stash_push_refuses_when_a_stat_settled_file_changes_before_publication() -> Result {
    use crate::lifecycle_support::crash::Paused;
    for generation_cache in ["auto", "false"] {
        for edit in [&b"changed while saving, longer\n"[..], b"FILE 9\n"] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            stash_fixture(root, "sha1", 40, 0)?;
            git(root, &["config", "rgit.apfsGenCache", generation_cache])?;
            // Settle every row: no entry shares the index's second.
            std::thread::sleep(std::time::Duration::from_millis(1100));
            git(
                root,
                &["update-index", "-q", "--refresh", "--force-write-index"],
            )?;
            let mut command = ours(root);
            command.args(["stash", "push", "-u", "-m", "w12"]);
            let paused = Paused::spawn(&mut command, "stash.before-save")?;
            assert_eq!(fs::read(root.join("d4/f0009"))?, b"file 9\n");
            fs::write(root.join("d4/f0009"), edit)?;
            let output = paused.release()?;
            assert_eq!(output.status.code(), Some(128), "{output:?}");
            assert!(git(root, &["stash", "list"])?.stdout.is_empty());
            assert_eq!(fs::read(root.join("d4/f0009"))?, edit);
            worktree_is_dirty(root)?;
            assert!(locks(&root.join(".git"))?.is_empty());
            git(root, &["fsck", "--strict", "--no-dangling"])?;
            // The next save takes the late edit too.
            passed(ours(root).args(["stash", "push", "-u"]).output()?)?;
            assert_eq!(git(root, &["show", "stash:d4/f0009"])?.stdout, edit);
        }
    }
    Ok(())
}

/// Bytes changed through a shared mapping leave the stat data as it was.
/// The save must still take them, with the mapping live and after its last
/// unmap, with and without the write-generation cache. The index is
/// rewritten a second later, so no row is racy and none is compared by
/// content for that reason.
#[cfg(target_os = "macos")]
#[test]
fn stash_push_takes_live_and_final_unmap_edits_of_a_stat_clean_file() -> Result {
    use crate::lifecycle_support::proc::{DEADLINE, run_within};
    let gate =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for phase in ["live", "final-unmap"] {
        for generation_cache in ["auto", "false"] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            stash_fixture(root, "sha1", 12, 0)?;
            git(root, &["config", "rgit.apfsGenCache", generation_cache])?;
            let original = b"mapped bytes, long enough to stay one size\n".repeat(64);
            fs::write(root.join("mapped"), &original)?;
            git(root, &["add", "mapped"])?;
            git(root, &["commit", "-qm", "mapped"])?;
            std::thread::sleep(std::time::Duration::from_millis(1100));
            git(
                root,
                &["update-index", "-q", "--refresh", "--force-write-index"],
            )?;
            let mut helper = Command::new("python3");
            for (key, value) in ours(root).get_envs() {
                match value {
                    Some(value) => helper.env(key, value),
                    None => helper.env_remove(key),
                };
            }
            helper
                .current_dir(root)
                .arg(&gate)
                .arg(root)
                .args([phase, "::command::", env!("CARGO_BIN_EXE_rgit"), "-C"])
                .arg(root)
                .args(["stash", "push", "-u", "-m", "mapped"]);
            let result = run_within(&mut helper, DEADLINE)?;
            let report = String::from_utf8_lossy(&result.stdout);
            if report.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                eprintln!("{report}");
                continue;
            }
            assert!(
                result.status.success()
                    && report.contains("STATUS PASS APFS")
                    && report.contains("RESULT 0 "),
                "{phase} {generation_cache}: {result:?}"
            );
            let changed: Vec<u8> = original.iter().map(|byte| byte ^ 1).collect();
            assert_eq!(
                git(root, &["show", "stash:mapped"])?.stdout,
                changed,
                "{phase} {generation_cache}"
            );
            assert_eq!(fs::read(root.join("mapped"))?, original);
            assert!(git(root, &STATUS)?.stdout.is_empty());
            git(root, &["fsck", "--strict", "--no-dangling"])?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------
// PWR-1130: apply --cached under GIT_INDEX_FILE
// ---------------------------------------------------------------------

const PATCH: &[u8] =
    b"diff --git a/sub/f b/sub/f\n--- a/sub/f\n+++ b/sub/f\n@@ -1 +1 @@\n-old\n+new\n";

fn apply_fixture(root: &Path, hash: &str) -> Result<Vec<u8>> {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    quiet(root)?;
    fs::create_dir_all(root.join("sub"))?;
    fs::write(root.join("sub/f"), b"old\n")?;
    fs::write(root.join("cold"), b"cold\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    fs::write(root.join(".git/edit.patch"), PATCH)?;
    Ok(fs::read(root.join(".git/index"))?)
}

fn tree_of(root: &Path, index: &Path) -> Result<Vec<u8>> {
    Ok(passed(
        git_command(root)
            .env("GIT_INDEX_FILE", index)
            .arg("write-tree")
            .output()?,
    )?
    .stdout)
}

/// The same command on twin repositories, for every way to name an index:
/// outside the repository, inside `.git`, in the worktree, and relative,
/// which both tools take from the top of the worktree even in a
/// subdirectory.
#[test]
fn apply_cached_patches_the_index_git_index_file_names_like_git() -> Result {
    for hash in ["sha1", "sha256"] {
        let (ours_dir, oracle, outside) = (
            tempfile::tempdir()?,
            tempfile::tempdir()?,
            tempfile::tempdir()?,
        );
        let (root, other) = (ours_dir.path(), oracle.path());
        // Stat data makes each repository's index bytes its own.
        let originals = [apply_fixture(other, hash)?, apply_fixture(root, hash)?];
        let far = outside.path().join("far");
        let far = far.to_str().ok_or("path")?;
        for (value, cwd, file) in [
            (far, "", outside.path().join("far")),
            (".git/alternate", "", PathBuf::from(".git/alternate")),
            ("in-worktree.idx", "", PathBuf::from("in-worktree.idx")),
            // Relative to the top, not to `sub`.
            ("from-top.idx", "sub", PathBuf::from("from-top.idx")),
        ] {
            let mut trees = Vec::new();
            for ((tool, repo), original) in
                [("git", other), ("rgit", root)].into_iter().zip(&originals)
            {
                let path = repo.join(&file);
                fs::write(&path, original)?;
                let run = |args: &[&str]| -> Result<Output> {
                    let mut command = if tool == "git" {
                        git_command(repo)
                    } else {
                        ours(repo)
                    };
                    Ok(command
                        .current_dir(repo.join(cwd))
                        .env("GIT_INDEX_FILE", value)
                        .args(args)
                        .output()?)
                };
                let patch = repo.join(".git/edit.patch");
                let patch = patch.to_str().ok_or("path")?;
                let checked = run(&["apply", "--cached", "--check", patch])?;
                assert_eq!(
                    checked.status.code(),
                    Some(0),
                    "{tool} {value}: {checked:?}"
                );
                assert_eq!(&fs::read(&path)?, original, "{tool} {value}");

                let applied = run(&["apply", "--cached", patch])?;
                assert_eq!(
                    applied.status.code(),
                    Some(0),
                    "{tool} {value}: {applied:?}"
                );
                assert!(applied.stdout.is_empty() && applied.stderr.is_empty());
                trees.push(tree_of(repo, &path)?);
                assert_eq!(
                    &fs::read(repo.join(".git/index"))?,
                    original,
                    "{tool} {value} changed the repository's own index"
                );
                assert_eq!(fs::read(repo.join("sub/f"))?, b"old\n");
                assert!(file.is_absolute() || !repo.join("sub").join(&file).exists());

                // It no longer applies; the reverse does.
                let again = run(&["apply", "--cached", patch])?;
                assert_eq!(again.status.code(), Some(1), "{tool} {value}: {again:?}");
                assert!(text(&again).starts_with("error: "), "{again:?}");
                let reversed = run(&["apply", "--cached", "-R", patch])?;
                assert_eq!(reversed.status.code(), Some(0), "{tool}: {reversed:?}");
                trees.push(tree_of(repo, &path)?);
                let mut lock = path.clone().into_os_string();
                lock.push(".lock");
                assert!(!Path::new(&lock).exists());
            }
            assert_eq!(trees[..2], trees[2..], "{hash} {value}");
            assert_ne!(trees[0], trees[1]);
            assert_eq!(trees[1], git(root, &["rev-parse", "HEAD^{tree}"])?.stdout);
        }
        assert!(!root.join(".git/rgit-apply").exists());
        git(root, &["fsck", "--strict", "--no-dangling"])?;
    }
    Ok(())
}

/// Modes that also need the worktree, a merge or reject files would have to
/// mix the named index with state that belongs to the repository's own.
/// They refuse before the first write. Naming the repository's own index
/// changes nothing about them.
#[test]
fn apply_modes_beyond_cached_refuse_an_alternate_index_before_writing() -> Result {
    let (dir, outside) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let root = dir.path();
    let original = apply_fixture(root, "sha1")?;
    let alternate = outside.path().join("alternate");
    fs::write(&alternate, &original)?;
    let objects = git(root, &["count-objects", "-v"])?.stdout;
    for mode in [
        &["--index"][..],
        &["--3way"],
        &["--cached", "--3way"],
        &["--intent-to-add"],
        &["--cached", "--reject"],
        &["--index", "--reject"],
        &["--index", "--check"],
    ] {
        let output = ours(root)
            .env("GIT_INDEX_FILE", &alternate)
            .arg("apply")
            .args(mode)
            .arg(".git/edit.patch")
            .output()?;
        assert_eq!(output.status.code(), Some(128), "{mode:?}: {output:?}");
        assert!(
            text(&output).contains("unsupported capability: GIT_INDEX_FILE with apply"),
            "{mode:?}: {output:?}"
        );
        assert_eq!(fs::read(&alternate)?, original, "{mode:?}");
        assert_eq!(fs::read(root.join(".git/index"))?, original, "{mode:?}");
        assert_eq!(fs::read(root.join("sub/f"))?, b"old\n", "{mode:?}");
        assert!(!root.join("sub/f.rej").exists());
        assert_eq!(git(root, &["count-objects", "-v"])?.stdout, objects);
    }
    // A worktree-only patch does not read an index at all.
    passed(
        ours(root)
            .env("GIT_INDEX_FILE", &alternate)
            .args(["apply", ".git/edit.patch"])
            .output()?,
    )?;
    assert_eq!(fs::read(root.join("sub/f"))?, b"new\n");
    assert_eq!(fs::read(&alternate)?, original);
    fs::write(root.join("sub/f"), b"old\n")?;

    for own in [".git/index".into(), root.join(".git/index")] {
        let own: PathBuf = own;
        passed(
            ours(root)
                .env("GIT_INDEX_FILE", &own)
                .args(["apply", "--index", ".git/edit.patch"])
                .output()?,
        )?;
        assert_eq!(git(root, &["show", ":sub/f"])?.stdout, b"new\n");
        assert_eq!(fs::read(root.join("sub/f"))?, b"new\n");
        passed(
            ours(root)
                .env("GIT_INDEX_FILE", &own)
                .args(["apply", "--index", "-R", ".git/edit.patch"])
                .output()?,
        )?;
        passed(
            ours(root)
                .env("GIT_INDEX_FILE", &own)
                .args(["apply", "--cached", ".git/edit.patch"])
                .output()?,
        )?;
        assert_eq!(git(root, &["show", ":sub/f"])?.stdout, b"new\n");
        assert_eq!(fs::read(root.join("sub/f"))?, b"old\n");
        git(root, &["reset", "-q"])?;
    }
    assert_eq!(fs::read(&alternate)?, original);
    Ok(())
}

/// The named index is replaced by one rename under its own lock. A crash
/// before the rename leaves the old file and the dead writer's lock, which
/// no later run removes. A crash after it leaves the new file. The blob is
/// stored before either.
#[cfg(debug_assertions)]
#[test]
fn apply_cached_alternate_index_crash_cuts_leave_the_old_or_the_new_file() -> Result {
    use crate::lifecycle_support::crash::expect_abort;
    for hash in ["sha1", "sha256"] {
        let (oracle, outside) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let original = apply_fixture(oracle.path(), hash)?;
        let expected_index = outside.path().join("expected");
        fs::write(&expected_index, &original)?;
        passed(
            git_command(oracle.path())
                .env("GIT_INDEX_FILE", &expected_index)
                .args(["apply", "--cached", ".git/edit.patch"])
                .output()?,
        )?;
        let expected = tree_of(oracle.path(), &expected_index)?;
        let blob = passed(
            git_command(oracle.path())
                .env("GIT_INDEX_FILE", &expected_index)
                .args(["rev-parse", ":sub/f"])
                .output()?,
        )?
        .stdout;
        let blob = String::from_utf8(blob)?;

        for cut in [
            "apply.index-file-before-lock",
            "apply.index-file-locked",
            "apply.index-file-published",
        ] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let original = apply_fixture(root, hash)?;
            git(root, &["config", "core.fsync", "all"])?;
            let alternate = outside.path().join(format!("alternate-{}", cut.len()));
            let lock = outside.path().join(format!("alternate-{}.lock", cut.len()));
            fs::write(&alternate, &original)?;
            let apply = |failpoint: Option<&str>| -> Result<Output> {
                let mut command = ours(root);
                if let Some(failpoint) = failpoint {
                    command.env("RGIT_FAILPOINT", failpoint);
                }
                Ok(command
                    .env("GIT_INDEX_FILE", &alternate)
                    .args(["apply", "--cached", ".git/edit.patch"])
                    .output()?)
            };
            expect_abort(&apply(Some(cut))?, cut)?;
            // Objects before names, at every cut.
            git(root, &["cat-file", "-e", blob.trim()])?;
            assert_eq!(fs::read(root.join(".git/index"))?, original, "{cut}");
            assert!(locks(&root.join(".git"))?.is_empty(), "{cut}");
            assert!(!root.join(".git/rgit-apply").exists());
            git(root, &["fsck", "--strict", "--no-dangling"])?;
            match cut {
                "apply.index-file-before-lock" => {
                    assert_eq!(fs::read(&alternate)?, original);
                    assert!(!lock.exists());
                }
                "apply.index-file-locked" => {
                    assert_eq!(fs::read(&alternate)?, original);
                    let held = fs::read(&lock)?;
                    // The lock of a dead writer still refuses the next one.
                    let refused = apply(None)?;
                    assert_eq!(refused.status.code(), Some(128), "{refused:?}");
                    assert_eq!(fs::read(&lock)?, held);
                    assert_eq!(fs::read(&alternate)?, original);
                    // Only the operator retires it.
                    fs::remove_file(&lock)?;
                }
                _ => {
                    assert!(!lock.exists());
                    assert_eq!(tree_of(root, &alternate)?, expected, "{hash} {cut}");
                    let again = apply(None)?;
                    assert_eq!(again.status.code(), Some(1), "{again:?}");
                    fs::remove_file(&alternate)?;
                    continue;
                }
            }
            passed(apply(None)?)?;
            assert_eq!(tree_of(root, &alternate)?, expected, "{hash} {cut}");
            assert!(!lock.exists());
            fs::remove_file(&alternate)?;
        }
    }
    Ok(())
}

/// Another writer replaces the named index after the patch was planned on
/// it. The comparison under the lock must refuse, and keep the other
/// writer's file.
#[cfg(debug_assertions)]
#[test]
fn apply_cached_alternate_index_refuses_an_index_that_changed_after_planning() -> Result {
    use crate::lifecycle_support::crash::Paused;
    let (dir, outside) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let root = dir.path();
    let original = apply_fixture(root, "sha1")?;
    let alternate = outside.path().join("alternate");
    fs::write(&alternate, &original)?;
    let mut command = ours(root);
    command
        .env("GIT_INDEX_FILE", &alternate)
        .args(["apply", "--cached", ".git/edit.patch"]);
    let paused = Paused::spawn(&mut command, "apply.index-file-before-lock")?;
    fs::write(root.join("cold"), b"another writer\n")?;
    passed(
        git_command(root)
            .env("GIT_INDEX_FILE", &alternate)
            .args(["add", "cold"])
            .output()?,
    )?;
    let theirs = fs::read(&alternate)?;
    assert_ne!(theirs, original);
    let output = paused.release()?;
    assert_eq!(output.status.code(), Some(128), "{output:?}");
    assert_eq!(fs::read(&alternate)?, theirs);
    assert!(!outside.path().join("alternate.lock").exists());
    assert_eq!(fs::read(root.join(".git/index"))?, original);
    // Planned again on the new file, the patch applies beside their change.
    passed(command.env_remove("RGIT_FAILPOINT").output()?)?;
    let listed = passed(
        git_command(root)
            .env("GIT_INDEX_FILE", &alternate)
            .args(["diff", "--cached", "--name-only"])
            .output()?,
    )?;
    assert_eq!(listed.stdout, b"cold\nsub/f\n");
    Ok(())
}

/// The named index is read through no stale view: bytes changed through a
/// shared mapping, which leave its stat data alone, are the bytes the
/// command plans on. Here they are not an index, so nothing is written.
#[cfg(target_os = "macos")]
#[test]
fn apply_cached_alternate_index_reads_live_and_final_unmap_edits() -> Result {
    use crate::lifecycle_support::proc::{DEADLINE, run_within};
    let gate =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for phase in ["live", "final-unmap"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let original = apply_fixture(root, "sha1")?;
        // The helper maps the file called `mapped` in the root.
        fs::write(root.join("mapped"), &original)?;
        let mut helper = Command::new("python3");
        for (key, value) in ours(root).get_envs() {
            match value {
                Some(value) => helper.env(key, value),
                None => helper.env_remove(key),
            };
        }
        helper
            .current_dir(root)
            .env("GIT_INDEX_FILE", "mapped")
            .arg(&gate)
            .arg(root)
            .args([phase, "::command::", env!("CARGO_BIN_EXE_rgit"), "-C"])
            .arg(root)
            .args(["apply", "--cached", ".git/edit.patch"]);
        let result = run_within(&mut helper, DEADLINE)?;
        let report = String::from_utf8_lossy(&result.stdout);
        if report.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
            eprintln!("{report}");
            continue;
        }
        assert!(
            result.status.success()
                && report.contains("STATUS PASS APFS")
                && report.contains("RESULT 128 "),
            "{phase}: {result:?}"
        );
        let changed: Vec<u8> = original.iter().map(|byte| byte ^ 1).collect();
        assert_eq!(fs::read(root.join("mapped"))?, changed, "{phase}");
        assert!(!root.join("mapped.lock").exists());
        assert_eq!(fs::read(root.join(".git/index"))?, original);
    }
    Ok(())
}
