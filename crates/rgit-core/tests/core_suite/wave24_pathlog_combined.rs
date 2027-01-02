//! Wave 24 Lane 1 (`PWR-1328` / `W24-A`) deterministic work-count, `n`/`2n`/`4n`
//! scaling, and dual-hash (SHA-1 & SHA-256) Git-parity regression tests:
//! - Lazy unindexed `log -n N -- <pathspec>` bounded by `O(visited_until_N)`,
//!   NOT `O(total_commits)`.
//! - Shallow directory-entry OID short-circuiting (`treesame_opt`) that never
//!   descends into large nested subtrees.
//! - TREESAME merge parent pruning skipping unrelated side branches.
//! - Indexed Bloom path-log and `CombinedContext` + batched `CombinedHistory`
//!   scaling and parity.
#![forbid(unsafe_code)]

use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, Repository,
    combined_diff::CombinedHistory,
    log_show::{HistoryDiff, HistoryOptions, MergeDiff, ShowDiff},
    rev_list::RevListOptions,
    store::{hotpath_counters, reset_hotpath_counters},
};
use std::{io::Write, path::Path, process::Stdio};

fn history_opts<'a>(walk: RevListOptions, paths: &'a [Vec<u8>]) -> HistoryOptions<'a> {
    HistoryOptions {
        walk,
        filters: Default::default(),
        paths,
        diff: HistoryDiff::None,
        similarity: Default::default(),
        graph: false,
        show_pulls: false,
        pickaxe: None,
        find_object: None,
        show_trees: false,
        pickaxe_regex: false,
        pickaxe_lines: None,
        line_trace: None,
        pickaxe_all: false,
        follow: false,
        decorate: Default::default(),
        abbreviation: None,
    }
}

fn run_fast_import(root: &Path, stream: &[u8]) -> Result {
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("stdin")?.write_all(stream)?;
    let status = child.wait()?;
    assert!(status.success(), "fast-import failed: {status}");
    Ok(())
}

fn git_stdout(root: &Path, args: &[&str]) -> Result<String> {
    let out = git_command(root).args(args).output()?;
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?)
}

fn build_deep_unindexed_history(root: &Path, hash: &str, total_commits: usize) -> Result {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    let mut stream = Vec::new();
    let mut ts = 1_700_000_000usize;
    let tail_hot = 20usize;
    let cold_count = total_commits.saturating_sub(tail_hot);

    for i in 1..=total_commits {
        ts += 60;
        let msg = format!("c{i}\n");
        let body = format!("v{i}\n");
        let path = if i == 1 || i > cold_count {
            "Formula/pkg.rb"
        } else {
            "other/noise.txt"
        };
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{i}\ncommitter A <a@b.test> {ts} +0000\ndata {}\n{msg}M 100644 inline {path}\ndata {}\n{body}",
            msg.len(),
            body.len()
        )?;
    }
    run_fast_import(root, &stream)?;
    git(root, &["repack", "-adf", "--window=0"])?;
    // Ensure NO commit-graph exists.
    let cg = root.join(".git/objects/info/commit-graph");
    assert!(!cg.exists(), "fixture must not have a commit-graph");
    Ok(())
}

#[test]
fn unindexed_pathlog_scales_with_output_not_total_history_n_2n_4n() -> Result {
    let mut commit_reads = Vec::new();
    let mut tree_reads = Vec::new();
    for total in [100usize, 200, 400] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        build_deep_unindexed_history(root, "sha1", total)?;
        let expected: Vec<String> = git_stdout(
            root,
            &[
                "-c",
                "core.commitGraph=false",
                "log",
                "-n",
                "10",
                "--format=%H",
                "--",
                "Formula",
            ],
        )?
        .lines()
        .map(str::to_owned)
        .collect();
        assert_eq!(expected.len(), 10);

        let repo = Repository::discover_history(root)?;
        let paths = [b"Formula".to_vec()];
        let opts = history_opts(
            RevListOptions {
                max_count: Some(10),
                ..Default::default()
            },
            &paths,
        );
        reset_hotpath_counters();
        let entries = repo.history_filtered(&[], &opts)?;
        let counters = hotpath_counters();

        let got: Vec<String> = entries.iter().map(|e| e.id.to_string()).collect();
        assert_eq!(got, expected, "total={total}");
        assert!(
            counters.odb_commit_reads <= 30,
            "total={total} read {} commits (expected O(N)=<=30, not O(total))",
            counters.odb_commit_reads
        );
        commit_reads.push(counters.odb_commit_reads);
        tree_reads.push(counters.odb_tree_reads);
    }
    // Work must stay flat across n=100, 2n=200, 4n=400.
    assert_eq!(commit_reads[0], commit_reads[1]);
    assert_eq!(commit_reads[1], commit_reads[2]);
    assert_eq!(tree_reads[0], tree_reads[1]);
    assert_eq!(tree_reads[1], tree_reads[2]);
    Ok(())
}

#[test]
fn unindexed_pathlog_shallow_dir_oid_short_circuits_large_subtrees_n_2n_4n() -> Result {
    let mut tree_reads = Vec::new();
    for width in [40usize, 80, 160] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", "sha1"])?;
        let mut stream = Vec::new();
        let mut ts = 1_700_000_000usize;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :1\ncommitter A <a@b.test> {ts} +0000\ndata 4\nroot"
        )?;
        for s in 0..width {
            writeln!(
                stream,
                "M 100644 inline Formula/sub{s:03}/deep/f.rb\ndata 2\nv0"
            )?;
        }
        writeln!(stream, "M 100644 inline other/x.txt\ndata 2\nx0")?;

        for i in 2..=20usize {
            ts += 60;
            let msg = format!("step {i}\n");
            let body = format!("val {i}\n");
            let path = if i % 3 == 0 {
                "Formula/sub000/deep/f.rb"
            } else {
                "other/x.txt"
            };
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{i}\ncommitter A <a@b.test> {ts} +0000\ndata {}\n{msg}M 100644 inline {path}\ndata {}\n{body}",
                msg.len(),
                body.len()
            )?;
        }
        run_fast_import(root, &stream)?;
        git(root, &["repack", "-adf", "--window=0"])?;

        let expected: Vec<String> = git_stdout(
            root,
            &[
                "-c",
                "core.commitGraph=false",
                "log",
                "-n",
                "5",
                "--format=%H",
                "--",
                "Formula",
            ],
        )?
        .lines()
        .map(str::to_owned)
        .collect();

        let repo = Repository::discover_history(root)?;
        let paths = [b"Formula".to_vec()];
        let opts = history_opts(
            RevListOptions {
                max_count: Some(5),
                ..Default::default()
            },
            &paths,
        );
        reset_hotpath_counters();
        let entries = repo.history_filtered(&[], &opts)?;
        let counters = hotpath_counters();
        let got: Vec<String> = entries.iter().map(|e| e.id.to_string()).collect();
        assert_eq!(got, expected, "width={width}");
        // Only root trees are read — never the `width` nested subtrees under Formula/.
        assert!(
            counters.odb_tree_reads <= 25,
            "width={width} read {} trees (must not descend into Formula/ subtrees)",
            counters.odb_tree_reads
        );
        tree_reads.push(counters.odb_tree_reads);
    }
    assert_eq!(tree_reads[0], tree_reads[1]);
    assert_eq!(tree_reads[1], tree_reads[2]);
    Ok(())
}

#[test]
fn unindexed_pathlog_treesame_merge_pruning_skips_side_branch_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;

        let mut stream = Vec::new();
        let mut mark = 1usize;
        let mut ts = 1_700_000_000usize;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata 4\nroot\nM 100644 inline Formula/a.rb\ndata 2\nv0\nM 100644 inline side/s.txt\ndata 2\ns0"
        )?;
        let root_mark = mark;

        // 6 Formula commits on main (with EARLIER timestamps than the side
        // branch so an unpruned committer-date priority queue would pop all
        // 150 unrelated side commits before reaching main!).
        let mut main_prev = root_mark;
        for k in 1..=6usize {
            mark += 1;
            ts += 60;
            let msg = format!("main {k}\n");
            let body = format!("m{k}\n");
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata {}\n{msg}from :{main_prev}\nM 100644 inline Formula/a.rb\ndata {}\n{body}",
                msg.len(),
                body.len()
            )?;
            main_prev = mark;
        }

        // 150-commit unrelated side branch with NEWER timestamps than main.
        let mut side_prev = root_mark;
        for k in 1..=150usize {
            mark += 1;
            ts += 30;
            let msg = format!("side {k}\n");
            let body = format!("s{k}\n");
            writeln!(
                stream,
                "commit refs/heads/side\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata {}\n{msg}from :{side_prev}\nM 100644 inline side/s.txt\ndata {}\n{body}",
                msg.len(),
                body.len()
            )?;
            side_prev = mark;
        }
        let side_tip = side_prev;

        // Also include a directory whose name starts with a leading space
        // (` dir/x.txt`) to guard 5-byte `40000 ` tree-mode parsing.
        mark += 1;
        ts += 60;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata 10\nmerge side\nfrom :{main_prev}\nmerge :{side_tip}\nM 100644 inline side/s.txt\ndata 4\ns150\nM 100644 inline  dir/x.txt\ndata 2\nx\n"
        )?;
        run_fast_import(root, &stream)?;
        git(root, &["repack", "-adf", "--window=0"])?;

        let expected: Vec<String> = git_stdout(
            root,
            &[
                "-c",
                "core.commitGraph=false",
                "log",
                "-n",
                "5",
                "--format=%H",
                "--",
                "Formula",
            ],
        )?
        .lines()
        .map(str::to_owned)
        .collect();
        assert_eq!(expected.len(), 5);

        let repo = Repository::discover_history(root)?;
        let paths = [b"Formula".to_vec()];
        let opts = history_opts(
            RevListOptions {
                max_count: Some(5),
                ..Default::default()
            },
            &paths,
        );
        reset_hotpath_counters();
        let entries = repo.history_filtered(&[], &opts)?;
        let counters = hotpath_counters();

        let got: Vec<String> = entries.iter().map(|e| e.id.to_string()).collect();
        assert_eq!(got, expected, "hash={hash}");
        // Must never load the 150-commit pruned side branch.
        assert!(
            counters.odb_commit_reads <= 20,
            "hash={hash} read {} commits (side branch was not pruned!)",
            counters.odb_commit_reads
        );
    }
    Ok(())
}

#[test]
fn indexed_pathlog_and_combined_context_scale_and_match_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut combined_reads = Vec::new();
        for merges in [16usize, 32, 64] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(root, &["init", "-qb", "main", "--object-format", hash])?;

            let mut stream = Vec::new();
            let mut mark = 1usize;
            let mut ts = 1_700_000_000usize;
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata 4\nroot\nM 100644 inline shared/x.txt\ndata 2\nv0\nM 100644 inline stable/s.txt\ndata 2\ns0"
            )?;
            let mut main_tip = mark;

            for i in 1..=merges {
                // Side commit modifying shared/x.txt
                mark += 1;
                ts += 30;
                let side_msg = format!("side {i}\n");
                let side_body = format!("side-val-{i}\n");
                writeln!(
                    stream,
                    "commit refs/heads/side\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata {}\n{side_msg}from :{main_tip}\nM 100644 inline shared/x.txt\ndata {}\n{side_body}",
                    side_msg.len(),
                    side_body.len()
                )?;
                let side_tip = mark;

                // Main commit modifying shared/x.txt differently
                mark += 1;
                ts += 30;
                let main_msg = format!("main {i}\n");
                let main_body = format!("main-val-{i}\n");
                writeln!(
                    stream,
                    "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata {}\n{main_msg}from :{main_tip}\nM 100644 inline shared/x.txt\ndata {}\n{main_body}",
                    main_msg.len(),
                    main_body.len()
                )?;
                let left_tip = mark;

                // Evil merge resolving shared/x.txt to a third value
                mark += 1;
                ts += 30;
                let merge_msg = format!("merge {i}\n");
                let merge_body = format!("resolved-{i}\n");
                writeln!(
                    stream,
                    "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata {}\n{merge_msg}from :{left_tip}\nmerge :{side_tip}\nM 100644 inline shared/x.txt\ndata {}\n{merge_body}",
                    merge_msg.len(),
                    merge_body.len()
                )?;
                main_tip = mark;
            }
            run_fast_import(root, &stream)?;
            git(root, &["repack", "-adf", "--window=0"])?;
            git(
                root,
                &["commit-graph", "write", "--reachable", "--changed-paths"],
            )?;

            let repo = Repository::discover_history(root)?;
            let opts = history_opts(
                RevListOptions {
                    merges: true,
                    max_count: Some(merges),
                    ..Default::default()
                },
                &[],
            );
            reset_hotpath_counters();
            let (entries, _, ctx) = repo.history_diff_report_with_combined(
                &[BStr::new(b"HEAD")],
                opts,
                None,
                None,
                MergeDiff::FullCombined,
            )?;
            assert_eq!(entries.len(), merges);
            let ctx = ctx.ok_or("indexed combined walk should produce CombinedContext")?;
            let selection = ShowDiff {
                style: HistoryDiff::None,
                paths: &[],
                similarity: rgit_core::SimilarityOptions {
                    history_renames: Some(false),
                    ..Default::default()
                },
                filter: None,
            };
            let mut with_ctx = CombinedHistory::with_context(&repo, ctx);
            let rows_ctx = with_ctx
                .pairs(&entries, &selection)?
                .ok_or("batched combined pairs")?;
            let counters = hotpath_counters();
            combined_reads.push(counters.odb_tree_reads);

            let mut fresh = CombinedHistory::new(&repo);
            let rows_fresh = fresh
                .pairs(&entries, &selection)?
                .ok_or("fresh batched combined pairs")?;
            assert_eq!(rows_ctx.len(), merges);
            assert_eq!(rows_ctx.len(), rows_fresh.len());
            for (a, b) in rows_ctx.iter().zip(&rows_fresh) {
                assert_eq!(a.len(), b.len());
                for (ra, rb) in a.iter().zip(b) {
                    assert_eq!(ra.path(), rb.path());
                    assert_eq!(
                        ra.statuses().collect::<Vec<_>>(),
                        rb.statuses().collect::<Vec<_>>()
                    );
                }
            }
        }
        // Tree reads should scale linearly (<= 2.5x per 2x merges), never quadratically.
        assert!(
            combined_reads[2] <= combined_reads[0].saturating_mul(6).max(64),
            "hash={hash} combined tree reads scaled superlinearly: {combined_reads:?}"
        );
    }
    Ok(())
}
