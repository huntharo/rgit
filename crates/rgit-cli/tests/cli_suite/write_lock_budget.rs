//! Deterministic budgets for lock acquisitions, the work done while a lock is
//! held, and durability barriers (PWR-855). The trace lists events in the
//! order they happen, so hold spans are measured in barriers, not in time.
use crate::support::{Result, git, git_command};
use std::{collections::BTreeMap, fs, path::Path, process::Command};

struct Trace(Vec<(String, String)>);

impl Trace {
    fn run(root: &Path, args: &[&str]) -> Result<Self> {
        Self::run_with(
            root,
            &["-c", "core.fsync=all", "-c", "core.fsyncMethod=batch"],
            args,
        )
    }

    fn run_default(root: &Path, args: &[&str]) -> Result<Self> {
        Self::run_with(root, &[], args)
    }

    fn run_with(root: &Path, prefix: &[&str], args: &[&str]) -> Result<Self> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
        command.current_dir(root).args(prefix).args(args);
        for (key, value) in git_command(root).get_envs() {
            match value {
                Some(value) => command.env(key, value),
                None => command.env_remove(key),
            };
        }
        let output = command.env("RGIT_TEST_TRACE_WRITES", "1").output()?;
        let stderr = String::from_utf8(output.stderr)?;
        assert!(output.status.success(), "{prefix:?} {args:?}: {stderr}");
        let events = stderr
            .lines()
            .filter_map(|line| line.strip_prefix("rgit-test-write "))
            .filter_map(|line| line.split_once(' '))
            .map(|(event, name)| (event.to_owned(), name.to_owned()))
            .collect();
        eprintln!("{prefix:?} {args:?} {events:?}");
        Ok(Self(events))
    }

    fn count(&self, event: &str) -> usize {
        self.0.iter().filter(|(kind, _)| kind == event).count()
    }

    fn acquired(&self) -> BTreeMap<&str, usize> {
        let mut out = BTreeMap::new();
        for (_, name) in self.0.iter().filter(|(kind, _)| kind == "acquire") {
            *out.entry(name.as_str()).or_default() += 1;
        }
        out
    }

    /// Drive flushes between taking the named lock and giving it up.
    fn flushes_while_holding(&self, lock: &str) -> usize {
        let mut held = false;
        let mut flushes = 0;
        for (event, name) in &self.0 {
            match event.as_str() {
                "acquire" if name == lock => held = true,
                "publish" | "release" if name == lock => held = false,
                "flush" if held => flushes += 1,
                _ => {}
            }
        }
        flushes
    }

    /// Nothing written before a rename may still be in a drive cache. The
    /// sharing ledger is exempt: losing it only repeats work.
    fn assert_published_after_flush(&self) {
        let mut owed = false;
        for (event, name) in &self.0 {
            match event.as_str() {
                "handoff" => owed = true,
                "flush" => owed = false,
                "publish" if name == "rgit-cow-ledger" => {}
                "publish" => assert!(
                    !owed || !cfg!(unix),
                    "{name} was published before its drive flush: {:?}",
                    self.0
                ),
                _ => {}
            }
        }
        assert!(self.count("handoff") > 0, "the trace saw no writes");
    }
}

fn fixture(root: &Path) -> Result {
    git(root, &["init", "-qb", "main"])?;
    for i in 0..40 {
        let dir = root.join(format!("d{}/s{}", i % 8, i % 3));
        fs::create_dir_all(&dir)?;
        fs::write(dir.join(format!("f{i}")), format!("{i}\n"))?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    git(root, &["checkout", "-qb", "side"])?;
    for i in 0..12 {
        fs::write(
            root.join(format!("d{}/s{}/f{i}", i % 8, i % 3)),
            format!("side {i}\n"),
        )?;
    }
    git(root, &["commit", "-qam", "side"])?;
    git(root, &["repack", "-adq"])?;
    git(root, &["checkout", "-q", "main"])?;
    Ok(())
}

/// The command, its locks, and its drive flush budget on Unix.
type Budget<'a> = (&'a [&'a str], &'a [(&'a str, usize)], usize);

#[test]
fn write_commands_stay_within_lock_and_flush_budgets() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fixture(root)?;
    let budgets: &[Budget<'_>] = &[
        // Blobs, then the index.
        (&["add", "."], &[("index", 1)], 2),
        // Trees and the commit, then the reference with both reflog lines.
        // Measure the dirty TREE refresh separately below.
        (&["commit", "-m", "edit"], &[("HEAD", 1), ("main", 1)], 2),
        // With a valid TREE there is no index publication.
        (
            &["commit", "--allow-empty", "-m", "cached"],
            &[("HEAD", 1), ("main", 1)],
            2,
        ),
        // Journal, worktree, index, HEAD. The index is locked once: its
        // stat data is part of the first publication.
        (
            &["checkout", "side"],
            &[
                ("HEAD", 1),
                ("checkout-projection.rgit", 1),
                ("index", 1),
                ("main", 1),
                ("packed-refs", 1),
                ("side", 1),
            ],
            4,
        ),
    ];
    for i in 20..24 {
        fs::write(
            root.join(format!("d{}/s{}/f{i}", i % 8, i % 3)),
            format!("edit {i}\n"),
        )?;
    }
    for (args, locks, flushes) in budgets {
        let mut trace = Trace::run(root, args)?;
        if *args == ["commit", "-m", "edit"] {
            // Cache publication gets one lock and one flush, after the
            // reference locks are released. Keep the original commit budget.
            let split = trace
                .0
                .iter()
                .position(|(event, name)| event == "acquire" && name == "index")
                .ok_or("missing cache-tree refresh")?;
            let refresh = Trace(trace.0.split_off(split));
            assert!(trace.0.iter().any(|(e, n)| e == "publish" && n == "main"));
            // Windows drops anchored locks by handle before the release
            // trace point. Check cleanup on disk on every platform.
            assert!(!root.join(".git/HEAD.lock").try_exists()?);
            #[cfg(not(windows))]
            assert!(trace.0.iter().any(|(e, n)| e == "release" && n == "HEAD"));
            assert_eq!(refresh.acquired(), BTreeMap::from([("index", 1)]));
            assert!(
                refresh
                    .0
                    .iter()
                    .any(|(e, n)| e == "publish" && n == "index")
            );
            refresh.assert_published_after_flush();
            assert!(refresh.count("flush") <= 1, "{:?}", refresh.0);
        }
        assert_eq!(
            trace.acquired(),
            locks.iter().copied().collect(),
            "{args:?}"
        );
        trace.assert_published_after_flush();
        if cfg!(unix) {
            assert!(
                trace.count("flush") <= *flushes,
                "{args:?} flushed {} times: {:?}",
                trace.count("flush"),
                trace.0
            );
        }
    }
    git(root, &["fsck", "--strict", "--no-dangling"])?;
    Ok(())
}

#[test]
fn fast_forward_merge_publishes_each_file_once() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fixture(root)?;
    let trace = Trace::run(root, &["merge", "--ff-only", "side"])?;
    let locks = trace.acquired();
    assert_eq!(locks.get("index"), Some(&1), "{locks:?}");
    assert_eq!(locks.get("ORIG_HEAD"), Some(&1), "{locks:?}");
    // The journal records `Applying`, then `Publishing`.
    let journal: usize = locks
        .iter()
        .filter(|(name, _)| name.contains("rgit") && !name.contains("guard"))
        .map(|(_, count)| count)
        .sum();
    assert!(journal <= 3, "{locks:?}");
    trace.assert_published_after_flush();
    if cfg!(unix) {
        // Journal and ORIG_HEAD, worktree, index and journal, reference.
        assert!(trace.count("flush") <= 4, "{:?}", trace.0);
    }
    git(root, &["fsck", "--strict", "--no-dangling"])?;
    Ok(())
}

/// Copy-on-write donors must not bring back one drive flush per file.
#[test]
fn checkout_from_a_donor_worktree_flushes_once_per_phase() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("main");
    let linked = tmp.path().join("linked");
    fs::create_dir(&root)?;
    fixture(&root)?;
    git(&root, &["checkout", "-q", "side"])?;
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            linked.to_str().ok_or("path")?,
            "main",
        ],
    )?;
    let trace = Trace::run(&linked, &["checkout", "--detach", "side"])?;
    trace.assert_published_after_flush();
    if cfg!(target_os = "macos") {
        // All twelve files were cloned, or the budget proves nothing.
        assert_eq!(trace.acquired().get("rgit-cow-ledger"), Some(&1));
        let ledger = fs::read_to_string(root.join(".git/rgit-cow-ledger"))?;
        assert_eq!(ledger.lines().count(), 1 + 2 * 12, "{ledger}");
    }
    if cfg!(unix) {
        // Journal, worktree, index, HEAD.
        assert!(trace.count("flush") <= 4, "{:?}", trace.0);
    }
    assert!(git(&linked, &["diff-files"])?.stdout.is_empty());
    git(&linked, &["diff", "--quiet", "side"])?;
    git(&linked, &["fsck", "--strict", "--no-dangling"])?;
    Ok(())
}

/// Hashing, compression and object flushes happen before a lock is taken.
#[test]
fn staging_and_commit_locks_cover_only_their_publication() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fixture(root)?;
    for size in [4, 40] {
        for i in 0..size {
            fs::write(
                root.join(format!("new-{size}-{i}")),
                format!("{size} {i}\n"),
            )?;
        }
        let add = Trace::run(root, &["add", "."])?;
        let commit = Trace::run(root, &["commit", "-m", "more"])?;
        for (trace, lock) in [(&add, "index"), (&commit, "HEAD"), (&commit, "main")] {
            assert!(
                trace.flushes_while_holding(lock) <= 1,
                "{lock} held across {:?}",
                trace.0
            );
        }
    }
    Ok(())
}

/// Concluding a merge plans, checks and writes its objects before it locks
/// the index. Only the journal and HEAD are flushed while it is held.
#[test]
fn merge_commit_locks_the_index_after_writing_objects() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fixture(root)?;
    fs::write(root.join("only-main"), "main\n")?;
    git(root, &["add", "only-main"])?;
    git(root, &["commit", "-qm", "diverge"])?;
    let merge = Trace::run(root, &["merge", "--no-ff", "--no-commit", "side"])?;
    merge.assert_published_after_flush();
    if cfg!(unix) {
        // Merged trees, journal and ORIG_HEAD, the three markers, worktree,
        // index and journal.
        assert!(merge.count("flush") <= 5, "{:?}", merge.0);
    }
    let commit = Trace::run(root, &["commit", "-m", "merged"])?;
    commit.assert_published_after_flush();
    assert_eq!(commit.acquired().get("index"), Some(&1), "{:?}", commit.0);
    if cfg!(unix) {
        assert!(commit.flushes_while_holding("index") <= 2, "{:?}", commit.0);
        // Merged trees, commit object (now traced through fsx::sync_file),
        // integration journal, and branch ref publication.
        assert!(commit.count("flush") <= 4, "{:?}", commit.0);
    }
    git(root, &["diff", "--quiet", "HEAD"])?;
    git(root, &["rev-parse", "--verify", "HEAD^2"])?;
    git(root, &["fsck", "--strict", "--no-dangling"])?;
    Ok(())
}

/// Locks stay constant and flushes grow only with bounded batches when the
/// number of changed files grows 4x (n, 2n, 4n) and when the repository does.
#[test]
fn locks_and_flushes_do_not_scale_with_changed_files() -> Result {
    let mut previous: Option<Vec<(usize, usize)>> = None;
    for (changed, unrelated) in [(24, 0), (48, 0), (96, 0), (96, 384)] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-qb", "main"])?;
        for i in 0..changed + unrelated {
            let dir = root.join(format!("d{}", i % 16));
            fs::create_dir_all(&dir)?;
            fs::write(dir.join(format!("f{i}")), format!("{i}\n"))?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;
        git(root, &["branch", "side"])?;
        let edit = |tag: &str| -> Result {
            for i in 0..changed {
                fs::write(
                    root.join(format!("d{}/f{i}", i % 16)),
                    format!("{tag} {i}\n"),
                )?;
            }
            Ok(())
        };
        edit("main")?;
        let mut counts = Vec::new();
        for args in [
            &["add", "."][..],
            &["commit", "-m", "edit"],
            &["checkout", "side"],
            &["merge", "--ff-only", "main"],
        ] {
            let trace = Trace::run(root, args)?;
            trace.assert_published_after_flush();
            let locks = trace.acquired().values().sum::<usize>();
            let flushes = trace.count("flush");
            // Installing objects or files flushes once per batch of at
            // least 24. Everything else is constant.
            let bound = if cfg!(unix) { 4 + changed / 24 } else { 0 };
            assert!(
                flushes <= bound,
                "{args:?} of {changed}: {flushes} flushes: {:?}",
                trace.0
            );
            counts.push((locks, flushes));
        }
        eprintln!("{changed}+{unrelated}: {counts:?}");
        if let Some(previous) = &previous {
            for (now, before) in counts.iter().zip(previous) {
                assert_eq!(now.0, before.0, "lock counts must not grow: {counts:?}");
            }
        }
        previous = Some(counts);
        git(root, &["fsck", "--strict", "--no-dangling"])?;
    }
    Ok(())
}

/// Under default `core.fsync` (`committed,-loose-object`), daily write
/// commands (`add`, `commit`, `checkout`, `merge`) issue zero file/directory
/// fsyncs and zero drive flushes while retaining identical lock discipline.
#[test]
fn default_core_fsync_issues_zero_flushes_on_daily_writes() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fixture(root)?;
    for i in 20..24 {
        fs::write(
            root.join(format!("d{}/s{}/f{i}", i % 8, i % 3)),
            format!("default-edit {i}\n"),
        )?;
    }
    git(root, &["branch", "base-ff"])?;
    for args in [
        &["add", "."][..],
        &["commit", "-m", "default-edit"],
        &["checkout", "base-ff"],
        &["merge", "--ff-only", "main"],
        &["checkout", "side"],
        &["merge", "--no-ff", "-m", "default-merge", "main"],
    ] {
        let trace = Trace::run_default(root, args)?;
        assert_eq!(trace.count("handoff"), 0, "{args:?}: {:?}", trace.0);
        assert_eq!(trace.count("flush"), 0, "{args:?}: {:?}", trace.0);
        assert_eq!(trace.count("dir-sync"), 0, "{args:?}: {:?}", trace.0);
    }
    git(root, &["fsck", "--strict", "--no-dangling"])?;
    Ok(())
}
