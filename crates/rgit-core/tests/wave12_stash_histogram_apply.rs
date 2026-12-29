//! Wave 12. Histogram stays exact where Git does (PWR-1128), a stash reads
//! only the files whose index stat data does not settle them (PWR-1125) and
//! `apply --cached` can target an index file outside the repository
//! (PWR-1130). C Git on a twin fixture is the oracle throughout.
use crate::common::{Result, fsck, git, git_command};
use rgit_core::{
    Repository,
    diff_options::alignment_work,
    patch_exchange::{FilePatch, parse},
    write::{LocalRepository, Signature},
};
use std::{
    fmt::Write as _,
    fs,
    path::Path,
    time::{Duration, SystemTime},
};

const ALGORITHMS: [&str; 4] = ["histogram", "patience", "myers", "minimal"];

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

/// No background maintenance: a detached `git maintenance` would take and
/// drop its own lock while a test compares the lock files of a crash.
fn quiet(root: &Path) -> Result {
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "maintenance.auto", "false"])?;
    Ok(())
}

fn init(hash: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    quiet(root)?;
    Ok(dir)
}

fn lines(names: impl IntoIterator<Item = usize>) -> String {
    names.into_iter().fold(String::new(), |mut text, name| {
        let _ = writeln!(text, "L{name}");
        text
    })
}

/// Stage `pairs` as the old side and leave the new side in the worktree,
/// then compare the patch of every algorithm with Git's.
fn same_patches(root: &Path, pairs: &[(String, String)], algorithms: &[&str]) -> Result {
    for (number, (old, _)) in pairs.iter().enumerate() {
        fs::write(root.join(format!("f{number:03}")), old)?;
    }
    git(root, &["add", "."])?;
    for (number, (_, new)) in pairs.iter().enumerate() {
        fs::write(root.join(format!("f{number:03}")), new)?;
    }
    for algorithm in algorithms {
        git(root, &["config", "diff.algorithm", algorithm])?;
        let expected = git(root, &["diff", "--full-index"])?.stdout;
        let actual = Repository::discover(root)?.diff_patch(false)?;
        if actual != expected {
            // Name the first pair that differs, not megabytes of patch.
            let split = |patch: &[u8]| -> Vec<String> {
                String::from_utf8_lossy(patch)
                    .split("diff --git ")
                    .map(str::to_owned)
                    .collect()
            };
            let (ours, theirs) = (split(&actual), split(&expected));
            let at = ours
                .iter()
                .zip(&theirs)
                .position(|(a, b)| a != b)
                .unwrap_or(ours.len().min(theirs.len()));
            panic!(
                "{algorithm}: first difference in section {at}\nrgit:\n{}\ngit:\n{}",
                ours.get(at).map_or("", String::as_str),
                theirs.get(at).map_or("", String::as_str)
            );
        }
    }
    Ok(())
}

/// Minimized from five files of Linux merge diffs. Every rare line of the
/// old side sits between copies of a common one. The scan that finds the
/// longest rare run used to stop at a step budget and hand the range to the
/// default search, which pairs different lines than Git's histogram does.
#[test]
fn histogram_finishes_the_scan_that_a_step_budget_used_to_cut_short() -> Result {
    let old = lines(
        (1..=13)
            .flat_map(|rare| [0, rare])
            .chain([14, 0])
            .collect::<Vec<_>>(),
    );
    let new = lines(
        std::iter::repeat_n(0, 16)
            .chain([15, 13, 16, 0, 0, 17, 14])
            .collect::<Vec<_>>(),
    );
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        same_patches(dir.path(), &[(old.clone(), new.clone())], &ALGORITHMS)?;
    }
    // The histogram result is not the default one, so this case can tell
    // the two apart.
    let dir = init("sha1")?;
    let root = dir.path();
    fs::write(root.join("f"), &old)?;
    git(root, &["add", "f"])?;
    fs::write(root.join("f"), &new)?;
    assert_ne!(
        git(root, &["diff", "--diff-algorithm=histogram"])?.stdout,
        git(root, &["diff", "--diff-algorithm=myers"])?.stdout
    );
    Ok(())
}

/// Anchors nest deeper than the 24 levels at which patience stops. Level
/// `i` has one unique line; everything else at that level is a common line
/// that only the next level's split can pair.
#[test]
fn histogram_recursion_has_no_depth_limit() -> Result {
    let dir = init("sha1")?;
    let depth = 200;
    let mut old = String::new();
    let mut new = String::new();
    for level in 0..depth {
        // A unique anchor, then filler that differs on each side.
        writeln!(old, "anchor {level}\nold only {level}\ncommon\ncommon")?;
        writeln!(new, "common\nanchor {level}\ncommon\nnew only {level}")?;
    }
    same_patches(dir.path(), &[(old, new)], &ALGORITHMS)
}

/// A line that occurs more than 64 times on the old side is not a histogram
/// anchor. Walk the count across that limit with rarer lines around it.
#[test]
fn histogram_matches_git_around_the_occurrence_limit() -> Result {
    let dir = init("sha1")?;
    let mut pairs = Vec::new();
    for count in 62..=67 {
        for shape in 0..4 {
            let mut old = String::new();
            let mut new = String::new();
            for i in 0..count {
                writeln!(old, "common")?;
                match shape {
                    // Only the common line can pair up.
                    0 => writeln!(old, "old {i}")?,
                    // A second line exactly at the limit.
                    1 if i < 64 => writeln!(old, "limit")?,
                    // Rare lines that compete with the common one.
                    2 if i % 9 == 0 => writeln!(old, "rare {}", i / 9)?,
                    _ => {}
                }
            }
            for i in 0..count + 3 {
                if shape == 2 && i % 7 == 0 {
                    writeln!(new, "rare {}", i / 7)?;
                }
                if shape == 1 && i % 2 == 0 {
                    writeln!(new, "limit")?;
                }
                writeln!(new, "common")?;
                if shape == 3 {
                    writeln!(new, "new {i}")?;
                }
            }
            pairs.push((old, new));
        }
    }
    same_patches(dir.path(), &pairs, &ALGORITHMS)
}

/// Seeded edits over small alphabets, where most lines repeat. The same
/// corpus keeps the other algorithms where they were.
#[test]
fn seeded_repetitive_files_match_git_for_every_algorithm() -> Result {
    for (hash, seed) in [("sha1", 0x57a5_4001_u64), ("sha256", 0x57a5_4002)] {
        let dir = init(hash)?;
        let mut random = Lcg(seed);
        let mut pairs = Vec::new();
        for case in 0..96 {
            let alphabet = [2, 3, 5, 9, 17, 40][case % 6];
            let length = [8, 40, 150, 400][case % 4];
            let old: Vec<usize> = (0..length).map(|_| random.below(alphabet)).collect();
            let mut new = old.clone();
            for _ in 0..1 + random.below(length / 4 + 1) {
                let at = random.below(new.len() + 1);
                match random.below(4) {
                    0 if at < new.len() => {
                        new.remove(at);
                    }
                    1 => new.insert(at, random.below(alphabet)),
                    // A unique line: a certain histogram anchor candidate.
                    2 => new.insert(at, 1000 + random.below(50)),
                    _ => {
                        // Move a block, which is where anchors disagree.
                        let from = random.below(new.len());
                        let take = (1 + random.below(12)).min(new.len() - from);
                        let block: Vec<usize> = new.drain(from..from + take).collect();
                        let to = random.below(new.len() + 1);
                        new.splice(to..to, block);
                    }
                }
            }
            pairs.push((lines(old), lines(new)));
        }
        same_patches(dir.path(), &pairs, &ALGORITHMS)?;
    }
    Ok(())
}

/// The scan that the budget used to cut is linear in the file: a line past
/// the occurrence limit ends its chain walk at once. Doubling the minimized
/// shape must not quadruple the work.
#[test]
fn histogram_work_on_alternating_common_lines_grows_linearly() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    git(root, &["config", "diff.algorithm", "histogram"])?;
    let mut work = Vec::new();
    for rare in [2_000, 4_000, 8_000] {
        let old = lines((1..=rare).flat_map(|line| [0, line]).chain([rare + 1, 0]));
        let new = lines(
            std::iter::repeat_n(0, rare + 3)
                .chain([rare + 2, rare, rare + 3, 0, 0, rare + 4, rare + 1])
                .collect::<Vec<_>>(),
        );
        fs::write(root.join("f"), &old)?;
        git(root, &["add", "f"])?;
        fs::write(root.join("f"), &new)?;
        let repo = Repository::discover(root)?;
        let before = alignment_work();
        let patch = repo.diff_patch(false)?;
        work.push(alignment_work() - before);
        assert_eq!(patch, git(root, &["diff", "--full-index"])?.stdout);
    }
    eprintln!("histogram alternating work: {work:?}");
    assert!(work[1] <= 3 * work[0] && work[2] <= 3 * work[1], "{work:?}");
    Ok(())
}

fn identity() -> Signature {
    Signature {
        name: b"Test".to_vec(),
        email: b"test@example.invalid".to_vec(),
        // 2026-01-01T00:00:00Z, the date the Git fixture helper exports.
        seconds: 1_767_225_600,
        offset_minutes: 0,
    }
}

/// `files` committed files with old timestamps, so that no index row is
/// racy, and then the same three edits and one untracked file everywhere.
fn stash_fixture(root: &Path, hash: &str, files: usize) -> Result {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    quiet(root)?;
    let old = SystemTime::now() - Duration::from_secs(3600);
    for number in 0..files {
        let dir = root.join(format!("d{}", number % 7));
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("f{number:04}"));
        fs::write(&path, format!("file {number}\n"))?;
        fs::File::options()
            .write(true)
            .open(&path)?
            .set_modified(old)?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    // Longer, same size, and gone.
    fs::write(root.join("d0/f0000"), b"a longer replacement\n")?;
    fs::write(root.join("d1/f0001"), b"FILE 1\n")?;
    fs::remove_file(root.join("d2/f0002"))?;
    fs::write(root.join("untracked"), b"new\n")?;
    Ok(())
}

fn stash_ids(root: &Path) -> Result<Vec<u8>> {
    Ok(git(
        root,
        &[
            "rev-parse",
            "refs/stash",
            "refs/stash^{tree}",
            "refs/stash^2",
            "refs/stash^3",
        ],
    )?
    .stdout)
}

/// The cost of a stash follows the number of files that changed, not the
/// number that are tracked. Before, each tracked file was read and its size
/// charged to one content budget, which a Linux checkout exhausts.
#[test]
fn stash_reads_only_files_whose_stat_data_does_not_settle_them() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut reads = Vec::new();
        for files in [50, 200, 800] {
            let (ours, oracle) = (tempfile::tempdir()?, tempfile::tempdir()?);
            let (root, other) = (ours.path(), oracle.path());
            stash_fixture(root, hash, files)?;
            stash_fixture(other, hash, files)?;
            // On APFS the default waits for a write-generation baseline
            // before it trusts stat data. Opt out, so that the stat path
            // under test is the one that runs on every platform.
            git(root, &["config", "rgit.apfsGenCache", "false"])?;
            git(other, &["stash", "push", "-u", "-m", "w12"])?;

            let local = LocalRepository::discover_tags(root)?;
            let before = LocalRepository::stash_capture_reads();
            let saved = local.push_stash(Some(b"w12"), true, false, &identity(), &identity())?;
            assert!(saved.is_some());
            reads.push(LocalRepository::stash_capture_reads() - before);

            assert_eq!(stash_ids(root)?, stash_ids(other)?, "{hash} {files}");
            let status = ["status", "--porcelain", "--untracked-files=all"];
            assert!(git(root, &status)?.stdout.is_empty());
            assert!(!root.join("untracked").exists());
            fsck(root)?;

            assert!(local.apply_stash(0, true, false)?.is_some());
            git(other, &["stash", "pop"])?;
            assert_eq!(git(root, &status)?.stdout, git(other, &status)?.stdout);
            assert_eq!(fs::read(root.join("d0/f0000"))?, b"a longer replacement\n");
            assert_eq!(fs::read(root.join("d1/f0001"))?, b"FILE 1\n");
            assert!(!root.join("d2/f0002").exists());
            assert_eq!(fs::read(root.join("untracked"))?, b"new\n");
            assert!(local.stashes()?.is_empty());
        }
        // The modified, the same-size and the deleted file.
        assert_eq!(reads, [3, 3, 3], "{hash}");
    }
    Ok(())
}

/// Under the default configuration the result is the same wherever stat
/// data may be trusted. Racy rows, written in the same second as the
/// index, are compared by content.
#[test]
fn stash_of_racy_and_default_configured_worktrees_matches_git() -> Result {
    for hash in ["sha1", "sha256"] {
        let (ours, oracle) = (tempfile::tempdir()?, tempfile::tempdir()?);
        for root in [ours.path(), oracle.path()] {
            git(root, &["init", "-qb", "main", "--object-format", hash])?;
            git(root, &["config", "core.autocrlf", "false"])?;
            quiet(root)?;
            for number in 0..40 {
                fs::write(root.join(format!("f{number:02}")), b"same size\n")?;
            }
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", "base"])?;
            // Same size, most likely the same second as the index.
            fs::write(root.join("f07"), b"SAME SIZE\n")?;
            fs::write(root.join("f08"), b"staged\n")?;
            git(root, &["add", "f08"])?;
            fs::write(root.join("f08"), b"staged, then edited\n")?;
        }
        let (root, other) = (ours.path(), oracle.path());
        git(other, &["stash", "push"])?;
        let local = LocalRepository::discover_tags(root)?;
        assert!(
            local
                .push_stash(None, false, false, &identity(), &identity())?
                .is_some()
        );
        let ids = [
            "rev-parse",
            "refs/stash",
            "refs/stash^{tree}",
            "refs/stash^2",
        ];
        assert_eq!(git(root, &ids)?.stdout, git(other, &ids)?.stdout);
        assert_eq!(fs::read(root.join("f07"))?, b"same size\n");
        assert!(local.apply_stash(0, true, true)?.is_some());
        git(other, &["stash", "pop", "--index"])?;
        for args in [&["status", "--porcelain"][..], &["ls-files", "--stage"]] {
            assert_eq!(git(root, args)?.stdout, git(other, args)?.stdout);
        }
        assert_eq!(fs::read(root.join("f07"))?, b"SAME SIZE\n");
        fsck(root)?;
    }
    Ok(())
}

fn edit(path: &str, old: &str, new: &str) -> Result<Vec<FilePatch>> {
    Ok(parse(
        format!(
            "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-{old}\n+{new}\n"
        )
        .as_bytes(),
        1,
        false,
    )?)
}

fn apply_fixture(root: &Path, hash: &str) -> Result {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    quiet(root)?;
    fs::create_dir_all(root.join("sub"))?;
    fs::write(root.join("sub/f"), b"old\n")?;
    fs::write(root.join("cold"), b"cold\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    Ok(())
}

fn tree_of(root: &Path, index: &Path) -> Result<Vec<u8>> {
    let output = git_command(root)
        .env("GIT_INDEX_FILE", index)
        .arg("write-tree")
        .output()?;
    assert!(output.status.success(), "{output:?}");
    Ok(output.stdout)
}

/// The named file is patched, wherever it lies, and the repository's own
/// index keeps its bytes. Git patching a copy of the same index names the
/// expected tree.
#[test]
fn apply_patches_the_named_index_file_and_leaves_the_repository_index() -> Result {
    for hash in ["sha1", "sha256"] {
        let (dir, outside) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let root = dir.path();
        apply_fixture(root, hash)?;
        let own = root.join(".git/index");
        let original = fs::read(&own)?;
        let patch = edit("sub/f", "old", "new")?;

        let expected_index = outside.path().join("expected");
        fs::write(&expected_index, &original)?;
        fs::write(
            root.join(".git/edit.patch"),
            b"--- a/sub/f\n+++ b/sub/f\n@@ -1 +1 @@\n-old\n+new\n",
        )?;
        let applied = git_command(root)
            .env("GIT_INDEX_FILE", &expected_index)
            .args(["apply", "--cached", ".git/edit.patch"])
            .output()?;
        assert!(applied.status.success(), "{applied:?}");
        let expected = tree_of(root, &expected_index)?;
        assert_ne!(expected, git(root, &["rev-parse", "HEAD^{tree}"])?.stdout);

        let repo = Repository::discover(root)?;
        for place in [
            outside.path().join("elsewhere"),
            root.join(".git/alternate"),
            root.join("in-worktree.idx"),
            root.join("sub/nested.idx"),
        ] {
            fs::write(&place, &original)?;
            // A check plans the same change and writes nothing.
            repo.apply_to_index_file(&patch, &place, true)?;
            assert_eq!(fs::read(&place)?, original, "{place:?}");

            repo.apply_to_index_file(&patch, &place, false)?;
            assert_eq!(tree_of(root, &place)?, expected, "{hash} {place:?}");
            assert_eq!(fs::read(&own)?, original, "{place:?}");
            assert_eq!(fs::read(root.join("sub/f"))?, b"old\n");
            let mut lock = place.clone().into_os_string();
            lock.push(".lock");
            assert!(!Path::new(&lock).exists());
            // Git reads what was written, as its own index.
            let listed = git_command(root)
                .env("GIT_INDEX_FILE", &place)
                .args(["ls-files", "--stage"])
                .output()?;
            assert!(listed.status.success(), "{listed:?}");

            // The patch no longer applies to the patched file.
            let patched = fs::read(&place)?;
            assert!(repo.apply_to_index_file(&patch, &place, false).is_err());
            assert!(repo.apply_to_index_file(&patch, &place, true).is_err());
            assert_eq!(fs::read(&place)?, patched);
        }
        assert!(!root.join(".git/rgit-apply").exists());
        assert!(
            git(root, &["status", "--porcelain", "-uno"])?
                .stdout
                .is_empty()
        );
        fsck(root)?;
    }
    Ok(())
}

/// The repository's own index, however it is named, takes the journaled
/// route that `apply --cached` always took.
#[test]
fn apply_to_the_repository_index_by_name_or_link_is_the_usual_apply() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    apply_fixture(root, "sha1")?;
    let own = root.join(".git/index");
    let patch = edit("sub/f", "old", "new")?;
    let repo = Repository::discover(root)?;
    repo.apply_to_index_file(&patch, &own, false)?;
    assert_eq!(git(root, &["show", ":sub/f"])?.stdout, b"new\n");

    let link = root.join("linked-index");
    if fs::hard_link(&own, &link).is_ok() {
        repo.apply_to_index_file(&edit("sub/f", "new", "newer")?, &link, false)?;
        assert_eq!(git(root, &["show", ":sub/f"])?.stdout, b"newer\n");
    } else {
        eprintln!("SKIP: no hard links here; the same-file route is not exercised");
    }
    Ok(())
}

/// Nothing is written for a lock name, a directory, a missing or damaged
/// index, or while another writer holds the lock, which is left alone.
#[test]
fn apply_refuses_unusable_index_files_and_respects_a_foreign_lock() -> Result {
    let (dir, outside) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let root = dir.path();
    apply_fixture(root, "sha1")?;
    let own = root.join(".git/index");
    let original = fs::read(&own)?;
    let patch = edit("sub/f", "old", "new")?;
    let repo = Repository::discover(root)?;
    let objects = || git(root, &["count-objects", "-v"]).map(|output| output.stdout);
    let before = objects()?;

    let alternate = outside.path().join("alternate");
    fs::write(&alternate, &original)?;
    assert!(
        repo.apply_to_index_file(&patch, &outside.path().join("alternate.lock"), false)
            .is_err()
    );
    assert!(
        repo.apply_to_index_file(&patch, &root.join(".git/index.lock"), false)
            .is_err()
    );
    assert!(!root.join(".git/index.lock").exists());
    assert!(!outside.path().join("alternate.lock").exists());

    let directory = outside.path().join("directory");
    fs::create_dir(&directory)?;
    assert!(repo.apply_to_index_file(&patch, &directory, false).is_err());
    assert!(
        repo.apply_to_index_file(&patch, &outside.path().join("missing/index"), false)
            .is_err()
    );

    let damaged = outside.path().join("damaged");
    let mut bytes = original.clone();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    fs::write(&damaged, &bytes)?;
    assert!(repo.apply_to_index_file(&patch, &damaged, false).is_err());
    assert_eq!(fs::read(&damaged)?, bytes);

    assert_eq!(fs::read(&own)?, original);
    // Each of these refusals came before the first object was written.
    assert_eq!(objects()?, before);

    // A held lock is found after the blob is stored, objects before names.
    // The stored blob is unreferenced and harmless.
    let lock = outside.path().join("alternate.lock");
    fs::write(&lock, b"another writer")?;
    assert!(repo.apply_to_index_file(&patch, &alternate, false).is_err());
    assert_eq!(fs::read(&lock)?, b"another writer");
    assert_eq!(fs::read(&alternate)?, original);
    fs::remove_file(&lock)?;

    assert_eq!(fs::read(&own)?, original);
    fsck(root)?;
    repo.apply_to_index_file(&patch, &alternate, false)?;
    assert_ne!(fs::read(&alternate)?, original);
    assert_eq!(tree_of(root, &alternate)?.len(), tree_of(root, &own)?.len());
    assert_ne!(tree_of(root, &alternate)?, tree_of(root, &own)?);
    Ok(())
}
