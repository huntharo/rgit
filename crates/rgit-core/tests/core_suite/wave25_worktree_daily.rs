//! Wave 25 Lane 3 (`PWR-1361`) deterministic `n`/`2n`/`4n` scaling, work-count,
//! corrupt-checksum precedence, and pure-line-diff parity coverage across:
//! 1. `diff --cached --stat` & `diff-index --cached HEAD` (`BorrowedV2Index` +
//!    pipelined checksum + O(changed) `TREE` cache-tree).
//! 2. `status -uno` (`root_cache_tree_matches` + raw-byte parallel stat).
//! 3. `diff --stat` (clean & modified, `fast_pure_line_counts` edge cases) &
//!    `diff-files --raw`.
//! 4. `add -A` (demand-driven work-stealing `prescan`, raw-byte `linux_clean`,
//!    `slab::encode` `cache.bind` skip).
//! 5. `checkout -q --detach HEAD~1` (incremental `TREE`, compact v4 delta
//!    journal, post-install checksum checkpoint).

use crate::common::{Result, fsck, git};
use rgit_core::{
    BStr, DiffSource, Repository, StatusOptions, UntrackedMode,
    diff_plumbing::measure_worktree_io,
    log_show::HistoryDiff,
    measure_status_perf,
    write::{AddOptions, CheckoutOptions, LocalRepository, SwitchTarget},
};
use std::{
    fs,
    path::Path,
    time::{Duration, SystemTime},
};

fn settle_index_future(root: &Path) -> Result {
    fs::File::options()
        .write(true)
        .open(root.join(".git/index"))?
        .set_modified(SystemTime::now() + Duration::from_secs(5))?;
    Ok(())
}

/// Build a skewed repository (`n` files, `> 64 KiB` index when `n >= 600`)
/// where `src/` holds ~75% of all files across nested subdirectories and
/// `docs/` + `scripts/` hold the remainder (modeling `vscode`/`go` skew).
fn build_skewed_repo(files: usize, hash: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
    let src_files = (files * 3) / 4;
    let other_files = files - src_files;
    for i in 0..src_files {
        let bucket = i % 8;
        let sub = (i / 8) % 4;
        let folder = root.join(format!("src/vs/pkg{bucket:02}/sub{sub:02}"));
        fs::create_dir_all(&folder)?;
        fs::write(
            folder.join(format!("mod_{i:04}.ts")),
            format!("export const id_{i} = {i};\n"),
        )?;
    }
    for i in 0..other_files {
        let group = if i % 2 == 0 { "docs" } else { "scripts" };
        let folder = root.join(format!("{group}/g{:02}", i % 4));
        fs::create_dir_all(&folder)?;
        fs::write(
            folder.join(format!("item_{i:04}.txt")),
            format!("item {i}\n"),
        )?;
    }
    fs::write(root.join("README.md"), "line 1\nline 2\nline 3\n")?;
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", "base"])?;
    settle_index_future(root)?;
    Ok(dir)
}

fn format_numstat(stats: &[rgit_core::log_show::FileStat]) -> String {
    let mut out = String::new();
    for s in stats {
        out.push_str(&format!(
            "{}\t{}\t{}\n",
            s.insertions,
            s.deletions,
            String::from_utf8_lossy(&s.path)
        ));
    }
    out
}

#[test]
fn diff_cached_stat_scales_o_changed_across_n_2n_4n_and_rejects_corrupt_index() -> Result {
    for files in [800usize, 1600, 3200] {
        let tmp = build_skewed_repo(files, "sha1")?;
        let root = tmp.path();
        assert!(
            fs::metadata(root.join(".git/index"))?.len() >= 64 * 1024,
            "fixture must exceed 64 KiB overlap threshold"
        );

        // Stage 1 modification + 1 addition.
        fs::write(
            root.join("README.md"),
            "line 1\nline 2\nline 3\nline 4\nline 5\n",
        )?;
        fs::write(root.join("staged_new.txt"), "alpha\nbeta\n")?;
        git(root, &["add", "-A"])?;

        let repo = Repository::discover(root)?;
        let (cached, io_cached) = measure_worktree_io(|| {
            repo.diff_with_options(DiffSource::HeadToIndex, &[], HistoryDiff::Stat, None)
        });
        let (changes, stat_text) = cached?;
        assert_eq!(changes.len(), 2, "files={files}: expected 2 staged changes");
        assert!(
            io_cached.lstats <= 32,
            "files={files}: diff --cached must stay O(1) metadata lstats (not O(n)), got {io_cached:?}"
        );
        assert_eq!(
            io_cached.file_reads, 0,
            "diff --cached must not read worktree files: {io_cached:?}"
        );

        let git_numstat = String::from_utf8(git(root, &["diff", "--cached", "--numstat"])?.stdout)?;
        assert_eq!(
            format_numstat(&stat_text.stats),
            git_numstat,
            "files={files}: diff --cached --numstat parity mismatch"
        );

        let (raw_rows, io_plumbing) = measure_worktree_io(|| {
            repo.diff_index_files(Some(BStr::new(b"HEAD")), &[], true, false)
        });
        assert_eq!(raw_rows?.len(), 2);
        assert!(
            io_plumbing.lstats <= 32,
            "files={files}: diff-index --cached must stay O(1) metadata lstats, got {io_plumbing:?}"
        );

        // Corrupt the last byte of `.git/index` checksum and verify every v2
        // fast path returns the concrete checksum error even when a competing
        // failure (such as an unresolved baseline revision or invalid diff
        // config) would otherwise trigger on an intact index.
        if files == 800 {
            // Intact-index control: unresolved baseline returns a non-checksum error.
            let missing_rev = BStr::new(b"refs/heads/does-not-exist-w25");
            let control_diff = repo
                .diff_with_options(
                    DiffSource::TreeToIndex(missing_rev),
                    &[],
                    HistoryDiff::Stat,
                    None,
                )
                .err()
                .ok_or("control TreeToIndex must fail on missing rev")?;
            assert!(
                !control_diff.to_string().to_lowercase().contains("checksum"),
                "intact control should fail on missing rev, not checksum: {control_diff}"
            );
            let control_plumbing = repo
                .diff_index_files(Some(missing_rev), &[], true, false)
                .err()
                .ok_or("control diff-index must fail on missing rev")?;
            assert!(
                !control_plumbing
                    .to_string()
                    .to_lowercase()
                    .contains("checksum"),
                "intact control should fail on missing rev, not checksum: {control_plumbing}"
            );

            // One-dirty-file worktree stat reuse check (#15): modifying 1 file
            // must not trigger a second full stat pass across all 800 entries.
            #[cfg(not(target_os = "macos"))]
            {
                let dirty_path = root.join("README.md");
                let orig = fs::read(&dirty_path)?;
                fs::write(&dirty_path, b"one-dirty-stat-reuse-check\n")?;
                let (st_report, st_io) = measure_worktree_io(|| {
                    repo.status_report(StatusOptions {
                        untracked: UntrackedMode::None,
                        ..Default::default()
                    })
                });
                let st_report = st_report?;
                assert!(st_report.tracked.iter().any(|t| t.entry.worktree == b'M'));
                assert!(
                    st_io.lstats <= files + 64,
                    "status -uno with 1 dirty file repeated full stat pass: {st_io:?}"
                );
                let (df_rows, df_io) = measure_worktree_io(|| repo.diff_files(&[]));
                assert_eq!(df_rows?.len(), 1);
                assert!(
                    df_io.lstats <= files + 64,
                    "diff-files with 1 dirty file repeated full stat pass: {df_io:?}"
                );
                fs::write(&dirty_path, orig)?;
                settle_index_future(root)?;
            }

            let idx_path = root.join(".git/index");
            let mut raw = fs::read(&idx_path)?;
            let last = raw.len() - 1;
            raw[last] ^= 0xff;
            fs::write(&idx_path, &raw)?;

            let repo_bad = Repository::discover(root)?;
            let assert_checksum_err = |label: &str, err: rgit_core::Error| {
                let msg = err.to_string().to_lowercase();
                assert!(
                    msg.contains("checksum"),
                    "{label}: expected concrete checksum error to outrank competing failure, got: {err}"
                );
            };
            assert_checksum_err(
                "diff --cached (competing missing rev)",
                repo_bad
                    .diff_with_options(
                        DiffSource::TreeToIndex(missing_rev),
                        &[],
                        HistoryDiff::Stat,
                        None,
                    )
                    .err()
                    .ok_or("diff --cached must reject corrupt index checksum")?,
            );
            assert_checksum_err(
                "diff-index --cached (competing missing rev)",
                repo_bad
                    .diff_index_files(Some(missing_rev), &[], true, false)
                    .err()
                    .ok_or("diff-index --cached must reject corrupt index checksum")?,
            );
            assert_checksum_err(
                "diff --stat",
                repo_bad
                    .diff_with_options(DiffSource::IndexToWorktree, &[], HistoryDiff::Stat, None)
                    .err()
                    .ok_or("diff --stat must reject corrupt index checksum")?,
            );
            assert_checksum_err(
                "diff-files",
                repo_bad
                    .diff_files(&[])
                    .err()
                    .ok_or("diff-files must reject corrupt index checksum")?,
            );
            assert_checksum_err(
                "status -uno",
                repo_bad
                    .status_report(StatusOptions {
                        untracked: UntrackedMode::None,
                        ..Default::default()
                    })
                    .err()
                    .ok_or("status -uno must reject corrupt index checksum")?,
            );
        }
    }
    Ok(())
}

#[test]
fn status_uno_and_diff_stat_v2_scale_linearly_and_match_pure_line_edges() -> Result {
    let mut uno_lstats = Vec::new();
    let mut clean_diff_lstats = Vec::new();
    let mut dirty_diff_reads = Vec::new();
    for files in [800usize, 1600, 3200] {
        let tmp = build_skewed_repo(files, "sha1")?;
        let root = tmp.path();
        let repo = Repository::discover(root)?;

        // 1. Clean `status -uno` via BorrowedV2Index + root_cache_tree_matches.
        let (status, io_status) = measure_worktree_io(|| {
            repo.status_report(StatusOptions {
                untracked: UntrackedMode::None,
                ..Default::default()
            })
        });
        assert!(status?.tracked.is_empty());
        uno_lstats.push(io_status.lstats);

        // 2. Clean `diff --stat` and `diff-files`.
        let ((clean_diff, clean_perf), io_clean) = measure_worktree_io(|| {
            measure_status_perf(|| {
                repo.diff_with_options(DiffSource::IndexToWorktree, &[], HistoryDiff::Stat, None)
            })
        });
        assert!(clean_diff?.0.is_empty());
        #[cfg(not(target_os = "macos"))]
        assert_eq!(clean_perf.clean_diff_exits, 1);
        let _ = clean_perf;
        clean_diff_lstats.push(io_clean.lstats);
        assert!(repo.diff_files(&[])?.is_empty());

        // 3. Single-file dirty `diff --stat` via small-dirty v2 path.
        fs::write(
            root.join("README.md"),
            "line 1\nline 2\nline 3\nappended 4\nappended 5\n",
        )?;
        let (dirty, io_dirty) = measure_worktree_io(|| {
            repo.diff_with_options(DiffSource::IndexToWorktree, &[], HistoryDiff::Stat, None)
        });
        let (dirty_changes, dirty_stat) = dirty?;
        assert_eq!(dirty_changes.len(), 1);
        assert_eq!(dirty_changes[0].path, b"README.md");
        let git_numstat = String::from_utf8(git(root, &["diff", "--numstat"])?.stdout)?;
        assert_eq!(format_numstat(&dirty_stat.stats), git_numstat);
        dirty_diff_reads.push(io_dirty.file_reads);
    }

    #[cfg(not(target_os = "macos"))]
    {
        assert!(
            uno_lstats[1] <= uno_lstats[0] * 3 && uno_lstats[2] <= uno_lstats[1] * 3,
            "non-linear status -uno lstats: {uno_lstats:?}"
        );
        assert!(
            clean_diff_lstats[1] <= clean_diff_lstats[0] * 3
                && clean_diff_lstats[2] <= clean_diff_lstats[1] * 3,
            "non-linear clean diff --stat lstats: {clean_diff_lstats:?}"
        );
    }
    assert!(
        dirty_diff_reads.iter().all(|&r| r <= 6),
        "expected O(1) worktree file_reads for 1 dirty file, got {dirty_diff_reads:?}"
    );
    let _ = (uno_lstats, clean_diff_lstats);

    // Pure-line insertion/deletion & no-trailing-newline edge parity vs C Git.
    let edge = tempfile::tempdir()?;
    let eroot = edge.path();
    git(eroot, &["init", "-q", "-b", "main"])?;
    fs::write(eroot.join("a_empty.txt"), b"")?;
    fs::write(eroot.join("b_nonempty.txt"), b"one\ntwo\nthree\n")?;
    fs::write(eroot.join("c_no_nl.txt"), b"first\nsecond")?;
    fs::write(eroot.join("d_mid.txt"), b"a\nb\nc\nd\ne\n")?;
    fs::write(eroot.join("e_mixed.txt"), b"top\nold1\nold2\nbottom\n")?;
    git(eroot, &["add", "-A"])?;
    git(eroot, &["commit", "-qm", "edges"])?;

    fs::write(eroot.join("a_empty.txt"), b"now has\ntwo lines")?;
    fs::write(eroot.join("b_nonempty.txt"), b"")?;
    fs::write(eroot.join("c_no_nl.txt"), b"first\nsecond\nthird")?;
    fs::write(eroot.join("d_mid.txt"), b"a\nb\ne\n")?;
    fs::write(
        eroot.join("e_mixed.txt"),
        b"top\nnew1\nnew2\nnew3\nbottom\n",
    )?;

    let repo = Repository::discover(eroot)?;
    let (_, wt_stat) =
        repo.diff_with_options(DiffSource::IndexToWorktree, &[], HistoryDiff::Stat, None)?;
    assert_eq!(
        format_numstat(&wt_stat.stats),
        String::from_utf8(git(eroot, &["diff", "--numstat"])?.stdout)?
    );
    git(eroot, &["add", "-A"])?;
    let (_, cached_stat) =
        repo.diff_with_options(DiffSource::HeadToIndex, &[], HistoryDiff::Stat, None)?;
    assert_eq!(
        format_numstat(&cached_stat.stats),
        String::from_utf8(git(eroot, &["diff", "--cached", "--numstat"])?.stdout)?
    );
    Ok(())
}

#[test]
fn add_all_skewed_work_stealing_and_slab_scale_linearly_n_2n_4n() -> Result {
    let mut add_lstats = Vec::new();
    let mut add_dir_opens = Vec::new();
    for files in [800usize, 1600, 3200] {
        let tmp = build_skewed_repo(files, "sha1")?;
        let root = tmp.path();
        fs::write(
            root.join("src/vs/pkg03/sub01/mod_0011.ts"),
            "export const changed = 1;\n",
        )?;
        fs::write(
            root.join("src/vs/pkg07/sub02/brand_new.ts"),
            "export const added = 2;\n",
        )?;

        let repo = Repository::discover(root)?;
        let (res, io) = measure_worktree_io(|| {
            repo.add_with_options(
                &[],
                AddOptions {
                    all: true,
                    ..Default::default()
                },
            )
        });
        res?;
        add_lstats.push(io.lstats);
        add_dir_opens.push(io.dir_opens);

        let porcelain = String::from_utf8(git(root, &["status", "--porcelain=v1"])?.stdout)?;
        assert_eq!(
            porcelain,
            "M  src/vs/pkg03/sub01/mod_0011.ts\nA  src/vs/pkg07/sub02/brand_new.ts\n"
        );
        // Verify TREE extension survived incremental slab::encode.
        let idx = fs::read(root.join(".git/index"))?;
        assert!(
            idx.windows(4).any(|w| w == b"TREE"),
            "add -A must retain TREE cache-tree extension"
        );
        fsck(root)?;
    }
    assert!(
        add_dir_opens[1] <= add_dir_opens[0] * 3 && add_dir_opens[2] <= add_dir_opens[1] * 3,
        "non-linear add -A dir_opens: {add_dir_opens:?}"
    );
    #[cfg(not(target_os = "macos"))]
    assert!(
        add_lstats[1] <= add_lstats[0] * 3 && add_lstats[2] <= add_lstats[1] * 3,
        "non-linear add -A lstats: {add_lstats:?}"
    );
    let _ = add_lstats;
    Ok(())
}

#[test]
fn checkout_incremental_tree_and_checkpoint_scale_linearly_n_2n_4n() -> Result {
    let mut co_lstats = Vec::new();
    for files in [800usize, 1600, 3200] {
        let tmp = build_skewed_repo(files, "sha1")?;
        let root = tmp.path();
        // Second commit adds a file early alphabetically (forcing `first_dirty = 8`)
        // and edits a file late alphabetically (so `min_installed >= 64 KiB` on
        // larger repos, exercising the post-install checksum checkpoint).
        fs::write(root.join("aaa_early_added.txt"), "early\n")?;
        fs::write(
            root.join("src/vs/pkg07/sub03/mod_0031.ts"),
            "export const v2 = 999;\n",
        )?;
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-qm", "second"])?;
        settle_index_future(root)?;

        let local = LocalRepository::discover(root)?;
        let (res, io) = measure_worktree_io(|| {
            local.checkout_with_options(
                SwitchTarget::Detached(BStr::new(b"HEAD~1")),
                CheckoutOptions {
                    quiet: true,
                    ..Default::default()
                },
            )
        });
        res?;
        co_lstats.push(io.lstats);
        assert!(!root.join("aaa_early_added.txt").exists());
        assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
        assert!(
            git(root, &["diff-files", "--name-status"])?
                .stdout
                .is_empty()
        );
        let idx = fs::read(root.join(".git/index"))?;
        assert!(
            idx.windows(4).any(|w| w == b"TREE"),
            "checkout must preserve TREE extension"
        );
        fsck(root)?;
    }
    #[cfg(not(target_os = "macos"))]
    assert!(
        co_lstats[1] <= co_lstats[0] * 3 && co_lstats[2] <= co_lstats[1] * 3,
        "non-linear checkout lstats: {co_lstats:?}"
    );
    let _ = co_lstats;
    Ok(())
}
