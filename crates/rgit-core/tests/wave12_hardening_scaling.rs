//! Wave 12 hardening (scaling). The stash capture (PWR-1125) and the
//! histogram search (PWR-1128) at n, 2n and 4n along one dimension each,
//! bounded by their own deterministic counters. C Git on a twin fixture
//! decides every result, and each test names the regression it would catch.
use crate::common::{Result, fsck, git};
use rgit_core::{
    Repository,
    diff_options::alignment_work,
    write::{LocalRepository, Signature},
};
use std::{
    fmt::Write as _,
    fs,
    path::Path,
    time::{Duration, SystemTime},
};

fn quiet(root: &Path) -> Result {
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "maintenance.auto", "false"])?;
    git(root, &["config", "core.autocrlf", "false"])?;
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
/// racy. Then `edits` of them change size, and `untracked` new files
/// appear.
fn stash_fixture(root: &Path, hash: &str, files: usize, edits: usize, untracked: usize) -> Result {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    quiet(root)?;
    let old = SystemTime::now() - Duration::from_secs(3600);
    let name = |number: usize| format!("d{}/f{number:04}", number % 7);
    for number in 0..files {
        fs::create_dir_all(root.join(format!("d{}", number % 7)))?;
        let path = root.join(name(number));
        fs::write(&path, format!("file {number}\n"))?;
        fs::File::options()
            .write(true)
            .open(&path)?
            .set_modified(old)?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    for edit in 0..edits {
        // Spread over the directories.
        let number = edit * (files / edits);
        fs::write(root.join(name(number)), format!("edited file {number}\n"))?;
    }
    for number in 0..untracked {
        fs::create_dir_all(root.join(format!("new{}", number % 3)))?;
        fs::write(
            root.join(format!("new{}/u{number:03}", number % 3)),
            format!("untracked {number}\n"),
        )?;
    }
    Ok(())
}

const STASH_IDS: [&str; 5] = [
    "rev-parse",
    "refs/stash",
    "refs/stash^{tree}",
    "refs/stash^2",
    "refs/stash^3",
];

/// One `stash push -u` through the library, with C Git's entry on a twin.
/// Returns the tracked files the capture read.
fn capture(hash: &str, files: usize, edits: usize, untracked: usize) -> Result<usize> {
    let (ours, oracle) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let (root, other) = (ours.path(), oracle.path());
    stash_fixture(root, hash, files, edits, untracked)?;
    stash_fixture(other, hash, files, edits, untracked)?;
    // On APFS the default waits for a write-generation baseline before it
    // trusts stat data. Opt out, so that the stat path under test is the
    // one that runs on every platform.
    git(root, &["config", "rgit.apfsGenCache", "false"])?;
    git(other, &["stash", "push", "-u", "-m", "w12"])?;

    let local = LocalRepository::discover_tags(root)?;
    let before = LocalRepository::stash_capture_reads();
    let saved = local.push_stash(Some(b"w12"), true, false, &identity(), &identity())?;
    let reads = LocalRepository::stash_capture_reads() - before;
    assert!(saved.is_some());
    let case = format!("{hash} files={files} edits={edits} untracked={untracked}");
    assert_eq!(
        git(root, &STASH_IDS)?.stdout,
        git(other, &STASH_IDS)?.stdout,
        "{case}"
    );
    let status = ["status", "--porcelain", "--untracked-files=all"];
    assert!(git(root, &status)?.stdout.is_empty(), "{case}");
    fsck(root)?;
    // C Git restores what rgit saved.
    git(root, &["stash", "pop", "-q"])?;
    git(other, &["stash", "pop", "-q"])?;
    assert_eq!(
        git(root, &status)?.stdout,
        git(other, &status)?.stdout,
        "{case}"
    );
    Ok(reads)
}

/// The capture along its three dimensions: tracked files that changed,
/// untracked files, and tracked files that did not change.
///
/// It reads one tracked file per file whose stat data does not settle it.
/// Eight hundred stat-clean files, or forty untracked ones, add nothing.
///
/// Catches: reading every tracked file to compare it (work that follows the
/// checkout, the limit that failed on a Linux tree), re-reading the edits
/// once per untracked file, and a capture that skips an edited file, which
/// the object IDs C Git writes would expose.
#[test]
fn stash_capture_reads_follow_the_edits_alone() -> Result {
    // 400 tracked files, 4 of them edited, and 2 untracked: the base of
    // every dimension.
    let base = capture("sha1", 400, 4, 2)?;
    let by_edits = [
        base,
        capture("sha1", 400, 8, 2)?,
        capture("sha1", 400, 16, 2)?,
    ];
    let by_untracked = [
        capture("sha1", 400, 4, 10)?,
        capture("sha1", 400, 4, 20)?,
        capture("sha1", 400, 4, 40)?,
    ];
    let by_files = [
        capture("sha1", 200, 4, 2)?,
        base,
        capture("sha1", 800, 4, 2)?,
    ];
    // The stat comparison does not depend on the hash. The entry does.
    let sha256 = [
        capture("sha256", 200, 4, 2)?,
        capture("sha256", 400, 8, 2)?,
        capture("sha256", 800, 16, 40)?,
    ];
    eprintln!(
        "stash capture reads by edits {by_edits:?}, by untracked {by_untracked:?}, \
         by tracked {by_files:?}, sha256 with all three growing {sha256:?}"
    );
    assert_eq!(by_edits, [4, 8, 16]);
    assert_eq!(by_untracked, [4, 4, 4]);
    assert_eq!(by_files, [4, 4, 4]);
    assert_eq!(sha256, [4, 8, 16]);
    Ok(())
}

fn lines(names: impl IntoIterator<Item = usize>) -> String {
    names.into_iter().fold(String::new(), |mut text, name| {
        let _ = writeln!(text, "L{name}");
        text
    })
}

/// The histogram search work of one pair, whose patch must be C Git's.
fn histogram_work(root: &Path, old: &str, new: &str) -> Result<usize> {
    fs::write(root.join("f"), old)?;
    git(root, &["add", "f"])?;
    fs::write(root.join("f"), new)?;
    let repo = Repository::discover(root)?;
    let before = alignment_work();
    let patch = repo.diff_patch(false)?;
    let work = alignment_work() - before;
    assert_eq!(patch, git(root, &["diff", "--full-index"])?.stdout);
    Ok(work)
}

fn histogram_repository() -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    quiet(root)?;
    git(root, &["config", "diff.algorithm", "histogram"])?;
    Ok(dir)
}

/// Nested anchors: each level has one unique line, and the lines around it
/// pair only after the level above has split the range. Before PWR-1128
/// the search gave up at 24 levels.
///
/// Every level scans what is left of its range once, so the work is at
/// most quadratic in the depth, as the algorithm is. It stays inside the
/// exact budget of 2^32 steps by a wide margin and the patch stays C Git's.
///
/// Catches: a scan that restarts from the top of the file at each level or
/// that re-indexes the whole file per range (cubic), and any return of a
/// depth or step limit, which changes the patch.
#[test]
fn histogram_work_on_nested_anchors_is_at_most_quadratic_in_depth() -> Result {
    let dir = histogram_repository()?;
    let mut work = Vec::new();
    for depth in [100, 200, 400] {
        let (mut old, mut new) = (String::new(), String::new());
        for level in 0..depth {
            writeln!(old, "anchor {level}\nold only {level}\ncommon\ncommon")?;
            writeln!(new, "common\nanchor {level}\ncommon\nnew only {level}")?;
        }
        work.push(histogram_work(dir.path(), &old, &new)?);
    }
    eprintln!("histogram nested anchors work by depth: {work:?}");
    // 4 lines a level on each side: n = 8 * depth lines in all.
    assert!(
        work[1] <= 4 * work[0] + 4096 && work[2] <= 4 * work[1] + 4096,
        "{work:?} grows faster than the square of the depth"
    );
    let lines = 8 * 400;
    assert!(work[2] <= lines * lines, "{work:?}");
    Ok(())
}

/// Lines that repeat, along two dimensions: the length of the files at a
/// fixed number of copies of each line, and the copies of each line at a
/// fixed length, across the 64 copies past which a line is no anchor.
///
/// The work follows the length and not the copies. Up to the limit more
/// copies cost nothing more. Past it no line is an anchor and the ordinary
/// search takes over, at about twice the work, which then stays the same
/// however many copies there are.
///
/// Catches: walking every copy of a line past the occurrence limit (work
/// that follows length times copies without bound), and rebuilding the
/// index of the whole file for every range.
#[test]
fn histogram_work_on_repeated_lines_is_linear_in_length_and_capped_in_copies() -> Result {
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
    /// `length` lines drawn from `length / copies` distinct ones, and the
    /// same lines with a tenth of them moved or replaced.
    fn pair(length: usize, copies: usize, seed: u64) -> (String, String) {
        let mut random = Lcg(seed);
        let alphabet = (length / copies).max(1);
        let old: Vec<usize> = (0..length).map(|_| random.below(alphabet)).collect();
        let mut new = old.clone();
        for edit in 0..length / 10 {
            let at = random.below(new.len());
            if edit % 2 == 0 {
                new[at] = 1_000_000 + edit;
            } else {
                let line = new.remove(at);
                let to = random.below(new.len() + 1);
                new.insert(to, line);
            }
        }
        (lines(old), lines(new))
    }
    let dir = histogram_repository()?;
    let root = dir.path();

    let mut by_length = Vec::new();
    for length in [2_000, 4_000, 8_000] {
        let (old, new) = pair(length, 16, 0x57a5_1128);
        by_length.push(histogram_work(root, &old, &new)?);
    }
    eprintln!("histogram repeated lines work by length: {by_length:?}");
    assert!(
        by_length[1] <= 3 * by_length[0] && by_length[2] <= 3 * by_length[1],
        "{by_length:?} grows faster than the files"
    );

    let mut by_copies = Vec::new();
    for copies in [16, 32, 64, 128, 256] {
        let (old, new) = pair(4_000, copies, 0x57a5_1129);
        by_copies.push(histogram_work(root, &old, &new)?);
    }
    eprintln!("histogram repeated lines work by copies of a line: {by_copies:?}");
    // 4,000 lines a side: walking each line's copies would cost 4,000 times
    // 256 at the last step, three times this bound.
    let low = by_copies.iter().copied().min().unwrap_or(0);
    let high = by_copies.iter().copied().max().unwrap_or(0);
    assert!(high <= 3 * low && high <= 80 * 4_000, "{by_copies:?}");
    Ok(())
}
