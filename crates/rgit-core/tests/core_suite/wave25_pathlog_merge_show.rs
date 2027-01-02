//! Wave 25 Lane 2 (`PWR-1360` / `W25-B`) deterministic work-count, `n`/`2n`/`4n`
//! scaling, dual-hash (SHA-1 & SHA-256) Git-parity, and failpoint recovery tests:
//! - Indexed commit-graph + changed-path Bloom `log -n N -- <file>` scaling and
//!   parallel history-ordered literal tree prefetch parity.
//! - `merge-base` bounded `fast_base` probe & verified-parent metadata reuse.
//! - `merge-tree` verified commit-tree reuse, untouched sibling skipping, and
//!   parallel header-verification + `plan_trees` overlap (`>= 64` changed files).
//! - `CombinedHistory` 3-way raw-byte prefix skip, validated-once tree cache,
//!   parallel worker scaling (`>= 16` merges), `combined_patch` (`--cc`/`-c`),
//!   and corrupt/unsorted tree fail-closed rejection.
//! - `--features failpoints` `object.before-publish` recovery for `merge-tree`.
#![forbid(unsafe_code)]

use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, GraphLimits, Repository,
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

#[test]
fn wave25_indexed_bloom_pathlog_scales_with_output_n_2n_4n_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut commit_reads = Vec::new();
        let mut tree_reads = Vec::new();
        for total in [120usize, 240, 480] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(root, &["init", "-qb", "main", "--object-format", hash])?;

            let mut stream = Vec::new();
            let mut ts = 1_700_000_000usize;
            let tail_window = 80usize;
            let cold_prefix = total.saturating_sub(tail_window);

            for i in 1..=total {
                ts += 60;
                let msg = format!("commit {i}\n");
                let body = format!("val {i}\n");
                // Touch target path 25 times inside the recent tail window,
                // plus once at the root; all `cold_prefix` commits touch noise.
                let touches_target = i == 1 || (i > cold_prefix && (i - cold_prefix) % 3 == 0);
                let path = if touches_target {
                    "src/runtime/proc.go"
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
            git(
                root,
                &["commit-graph", "write", "--reachable", "--changed-paths"],
            )?;

            let expected: Vec<String> = git_stdout(
                root,
                &[
                    "log",
                    "-n",
                    "20",
                    "--format=%H",
                    "--",
                    "src/runtime/proc.go",
                ],
            )?
            .lines()
            .map(str::to_owned)
            .collect();
            assert_eq!(expected.len(), 20, "{hash} total={total}");

            let repo = Repository::discover_history(root)?;
            let paths = [b"src/runtime/proc.go".to_vec()];
            let opts = history_opts(
                RevListOptions {
                    max_count: Some(20),
                    ..Default::default()
                },
                &paths,
            );
            reset_hotpath_counters();
            let entries = repo.history_filtered(&[], &opts)?;
            let counters = hotpath_counters();

            let got: Vec<String> = entries.iter().map(|e| e.id.to_string()).collect();
            assert_eq!(got, expected, "{hash} total={total}");
            assert!(
                counters.odb_commit_reads <= 30,
                "{hash} total={total}: read {} commits (expected O(output))",
                counters.odb_commit_reads
            );
            commit_reads.push(counters.odb_commit_reads);
            tree_reads.push(counters.odb_tree_reads);
        }
        // Work must stay flat across n=120, 2n=240, 4n=480 (independent of cold history).
        assert_eq!(
            commit_reads[0], commit_reads[1],
            "{hash} commit reads grew: {commit_reads:?}"
        );
        assert_eq!(
            commit_reads[1], commit_reads[2],
            "{hash} commit reads grew: {commit_reads:?}"
        );
        assert!(
            tree_reads[2] <= tree_reads[0].saturating_add(32),
            "{hash} tree reads grew across n/2n/4n: {tree_reads:?}"
        );
    }
    Ok(())
}

#[test]
fn wave25_merge_base_scales_with_divergence_not_history_n_2n_4n_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut visited_by_history = Vec::new();
        for base_history in [100usize, 200, 400] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(
                root,
                &["init", "--bare", "-qb", "main", "--object-format", hash],
            )?;

            let mut stream = Vec::new();
            let mut mark = 0usize;
            let mut ts = 1_700_000_000usize;
            for i in 1..=base_history {
                mark += 1;
                ts += 60;
                let msg = format!("base {i}\n");
                let body = format!("b{i}\n");
                writeln!(
                    stream,
                    "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata {}\n{msg}M 100644 inline base.txt\ndata {}\n{body}",
                    msg.len(),
                    body.len()
                )?;
            }
            let mb_mark = mark;
            // Diverge main by 40 commits and side by 35 commits (> fast_base 16-step cap).
            let mut left_tip = mb_mark;
            for i in 1..=40usize {
                mark += 1;
                ts += 60;
                let msg = format!("left {i}\n");
                let body = format!("l{i}\n");
                writeln!(
                    stream,
                    "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata {}\n{msg}from :{left_tip}\nM 100644 inline left.txt\ndata {}\n{body}",
                    msg.len(),
                    body.len()
                )?;
                left_tip = mark;
            }
            let mut right_tip = mb_mark;
            for i in 1..=35usize {
                mark += 1;
                ts += 60;
                let msg = format!("right {i}\n");
                let body = format!("r{i}\n");
                writeln!(
                    stream,
                    "commit refs/heads/side\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata {}\n{msg}from :{right_tip}\nM 100644 inline right.txt\ndata {}\n{body}",
                    msg.len(),
                    body.len()
                )?;
                right_tip = mark;
            }
            mark += 1;
            ts += 60;
            writeln!(
                stream,
                "commit refs/heads/merged\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata 6\nmerge\nfrom :{left_tip}\nmerge :{right_tip}\nM 100644 inline left.txt\ndata 4\nl40\nM 100644 inline right.txt\ndata 4\nr35\n"
            )?;
            run_fast_import(root, &stream)?;
            git(root, &["repack", "-adf", "--window=0"])?;
            git(root, &["commit-graph", "write", "--reachable"])?;

            let merge_hex = git_stdout(root, &["rev-parse", "refs/heads/merged"])?
                .trim()
                .to_owned();
            let p1 = format!("{merge_hex}^1");
            let p2 = format!("{merge_hex}^2");
            let expected: Vec<String> = git_stdout(root, &["merge-base", "--all", &p1, &p2])?
                .lines()
                .map(str::to_owned)
                .collect();
            assert_eq!(expected.len(), 1);

            let repo = Repository::discover_history(root)?;
            reset_hotpath_counters();
            let got: Vec<String> = repo
                .merge_bases(
                    BStr::new(p1.as_bytes()),
                    BStr::new(p2.as_bytes()),
                    GraphLimits::default(),
                )?
                .into_iter()
                .map(|id| id.to_string())
                .collect();
            let counters = hotpath_counters();

            assert_eq!(got, expected, "{hash} base_history={base_history}");
            // Must visit only O(left + right + 16-step cap) nodes, never base_history.
            assert!(
                counters.graph_visited_nodes <= 115,
                "{hash} base_history={base_history}: visited {} graph nodes",
                counters.graph_visited_nodes
            );
            // Only M, M^1, M^2, and mb need commit object reads.
            assert!(
                counters.odb_commit_reads <= 6,
                "{hash} base_history={base_history}: read {} commits",
                counters.odb_commit_reads
            );
            visited_by_history.push(counters.graph_visited_nodes);
        }
        assert_eq!(visited_by_history[0], visited_by_history[1]);
        assert_eq!(visited_by_history[1], visited_by_history[2]);
    }
    Ok(())
}

#[test]
fn wave25_merge_tree_parallel_verify_and_untouched_scaling_n_2n_4n_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut header_counts = Vec::new();
        for untouched_n in [80usize, 160, 320] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(
                root,
                &["init", "--bare", "-qb", "main", "--object-format", hash],
            )?;

            let mut stream = Vec::new();
            writeln!(
                stream,
                "commit refs/heads/main\nmark :1\ncommitter A <a@b.test> 1700000000 +0000\ndata 5\nbase\n"
            )?;
            for i in 0..untouched_n {
                let body = format!("keep{i:04}\n");
                writeln!(
                    stream,
                    "M 100644 inline stable/f_{i:04}.txt\ndata {}\n{body}",
                    body.len()
                )?;
            }
            // 70 changed files across left and right (>= 64 triggers parallel header verification).
            for i in 0..70usize {
                writeln!(stream, "M 100644 inline hot/item_{i:03}.txt\ndata 4\nold\n")?;
            }
            writeln!(
                stream,
                "commit refs/heads/left\nmark :2\ncommitter A <a@b.test> 1700000060 +0000\ndata 5\nleft\nfrom :1"
            )?;
            for i in 0..40usize {
                let body = format!("left-{i}\n");
                writeln!(
                    stream,
                    "M 100644 inline hot/item_{i:03}.txt\ndata {}\n{body}",
                    body.len()
                )?;
            }
            writeln!(
                stream,
                "commit refs/heads/right\nmark :3\ncommitter A <a@b.test> 1700000120 +0000\ndata 6\nright\nfrom :1"
            )?;
            for i in 40..70usize {
                let body = format!("right-{i}\n");
                writeln!(
                    stream,
                    "M 100644 inline hot/item_{i:03}.txt\ndata {}\n{body}",
                    body.len()
                )?;
            }
            run_fast_import(root, &stream)?;
            git(root, &["repack", "-adf", "--window=0"])?;
            git(root, &["commit-graph", "write", "--reachable"])?;

            let left_hex = git_stdout(root, &["rev-parse", "refs/heads/left"])?
                .trim()
                .to_owned();
            let right_hex = git_stdout(root, &["rev-parse", "refs/heads/right"])?
                .trim()
                .to_owned();
            let expected_tree =
                git_stdout(root, &["merge-tree", "--write-tree", &left_hex, &right_hex])?
                    .trim()
                    .to_owned();

            let repo = Repository::discover_history(root)?;
            reset_hotpath_counters();
            let merged = repo.merge_tree(
                BStr::new(left_hex.as_bytes()),
                BStr::new(right_hex.as_bytes()),
                None,
            )?;
            let counters = hotpath_counters();

            assert!(merged.conflicts.is_empty(), "{hash} n={untouched_n}");
            assert_eq!(
                merged.id.to_string(),
                expected_tree,
                "{hash} n={untouched_n}"
            );
            // Untouched `stable/` subtree must never be probed; header_lookups stays O(changed=70).
            assert!(
                counters.header_lookups <= 80 && counters.odb_blob_reads == 0,
                "{hash} n={untouched_n}: unexpected work {counters:?}"
            );
            header_counts.push(counters.header_lookups);
        }
        assert_eq!(header_counts[0], header_counts[1]);
        assert_eq!(header_counts[1], header_counts[2]);
    }
    Ok(())
}

#[test]
fn wave25_combined_diff_prefix_skip_and_parallel_workers_n_2n_4n_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut tree_reads = Vec::new();
        for merges in [16usize, 32, 64] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(root, &["init", "-qb", "main", "--object-format", hash])?;

            let mut stream = Vec::new();
            let mut mark = 1usize;
            let mut ts = 1_700_000_000usize;
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata 5\nroot\n"
            )?;
            // Wide root directory (180 stable entries) exercises 3-way raw-byte prefix skip.
            for f in 0..180usize {
                writeln!(stream, "M 100644 inline a_stable_{f:03}.txt\ndata 4\nval\n")?;
            }
            writeln!(stream, "M 100644 inline z_hot.txt\ndata 3\nv0\n")?;
            let mut main_tip = mark;

            for i in 1..=merges {
                mark += 1;
                ts += 30;
                let side_body = format!("side-{i}\n");
                writeln!(
                    stream,
                    "commit refs/heads/side\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata 5\nside\nfrom :{main_tip}\nM 100644 inline z_hot.txt\ndata {}\n{side_body}",
                    side_body.len()
                )?;
                let side_tip = mark;

                mark += 1;
                ts += 30;
                let left_body = format!("left-{i}\n");
                writeln!(
                    stream,
                    "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata 5\nleft\nfrom :{main_tip}\nM 100644 inline z_hot.txt\ndata {}\n{left_body}",
                    left_body.len()
                )?;
                let left_tip = mark;

                mark += 1;
                ts += 30;
                let resolved_body = format!("resolved-{i}\n");
                writeln!(
                    stream,
                    "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata 6\nmerge\nfrom :{left_tip}\nmerge :{side_tip}\nM 100644 inline z_hot.txt\ndata {}\n{resolved_body}",
                    resolved_body.len()
                )?;
                main_tip = mark;
            }
            run_fast_import(root, &stream)?;
            git(root, &["repack", "-adf", "--window=0"])?;
            git(root, &["commit-graph", "write", "--reachable"])?;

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
            let selection = ShowDiff {
                style: HistoryDiff::None,
                paths: &[],
                similarity: rgit_core::SimilarityOptions {
                    history_renames: Some(false),
                    ..Default::default()
                },
                filter: None,
            };
            let mut combined = match ctx {
                Some(ctx) => CombinedHistory::with_context(&repo, ctx),
                None => CombinedHistory::new(&repo),
            };
            let rows = combined
                .pairs(&entries, &selection)?
                .ok_or("expected batched combined pairs")?;
            let counters = hotpath_counters();
            tree_reads.push(counters.odb_tree_reads);

            assert_eq!(rows.len(), merges);
            for merge_rows in &rows {
                assert_eq!(merge_rows.len(), 1);
                assert_eq!(merge_rows[0].path(), b"z_hot.txt");
            }
        }
        // Linear scaling across n=16, 2n=32, 4n=64 (never quadratic).
        assert!(
            tree_reads[2] <= tree_reads[0].saturating_mul(6).max(64),
            "{hash} combined tree reads scaled superlinearly: {tree_reads:?}"
        );
    }
    Ok(())
}

#[test]
fn wave25_combined_diff_rejects_malformed_and_dotgit_entries_in_shared_prefix() -> Result {
    use std::process::Stdio;
    let hash_raw_object = |root: &Path, kind: &str, body: &[u8]| -> Result<String> {
        let mut child = git_command(root)
            .args(["hash-object", "-t", kind, "-w", "--stdin", "--literally"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child.stdin.as_mut().ok_or("stdin")?.write_all(body)?;
        let out = child.wait_with_output()?;
        assert!(
            out.status.success(),
            "hash-object failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    };
    let hex_to_bytes = |hex: &str| -> Result<Vec<u8>> {
        (0..hex.len())
            .step_by(2)
            .map(|i| Ok(u8::from_str_radix(&hex[i..i + 2], 16)?))
            .collect()
    };

    for (case, bad_prefix_entries) in [
        ("unsorted-prefix", vec![("b_first", "a_second")]),
        ("dotgit-prefix", vec![(".git", "a_ok")]),
    ] {
        for merges in [1usize, 16usize] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(root, &["init", "-qb", "main"])?;
            let b0 = hex_to_bytes(&hash_raw_object(root, "blob", b"v0\n")?)?;
            let b1 = hex_to_bytes(&hash_raw_object(root, "blob", b"v1\n")?)?;
            let b2 = hex_to_bytes(&hash_raw_object(root, "blob", b"v2\n")?)?;
            let b3 = hex_to_bytes(&hash_raw_object(root, "blob", b"v3\n")?)?;

            let make_tree = |suffix_blob: &[u8]| -> Result<String> {
                let mut raw = Vec::new();
                for &(n1, n2) in &bad_prefix_entries {
                    raw.extend_from_slice(format!("100644 {n1}\0").as_bytes());
                    raw.extend_from_slice(&b0);
                    raw.extend_from_slice(format!("100644 {n2}\0").as_bytes());
                    raw.extend_from_slice(&b0);
                }
                raw.extend_from_slice(b"100644 z_tail.txt\0");
                raw.extend_from_slice(suffix_blob);
                hash_raw_object(root, "tree", &raw)
            };
            let t_base = make_tree(&b0)?;
            let t_left = make_tree(&b1)?;
            let t_side = make_tree(&b2)?;
            let t_res = make_tree(&b3)?;

            let make_commit = |tree: &str, parents: &[&str], ts: usize| -> Result<String> {
                let mut body = format!("tree {tree}\n");
                for p in parents {
                    body.push_str(&format!("parent {p}\n"));
                }
                body.push_str(&format!(
                    "author A <a@b.test> {ts} +0000\ncommitter A <a@b.test> {ts} +0000\n\nc\n"
                ));
                hash_raw_object(root, "commit", body.as_bytes())
            };

            let mut tip = make_commit(&t_base, &[], 1_700_000_000)?;
            for i in 1..=merges {
                let side = make_commit(&t_side, &[&tip], 1_700_000_000 + i * 3)?;
                let left = make_commit(&t_left, &[&tip], 1_700_000_001 + i * 3)?;
                tip = make_commit(&t_res, &[&left, &side], 1_700_000_002 + i * 3)?;
            }
            git(root, &["update-ref", "refs/heads/main", &tip])?;

            let repo = Repository::discover_history(root)?;
            let opts = history_opts(
                RevListOptions {
                    merges: true,
                    max_count: Some(merges),
                    ..Default::default()
                },
                &[],
            );
            let (entries, _, ctx) = repo.history_diff_report_with_combined(
                &[BStr::new(b"HEAD")],
                opts,
                None,
                None,
                MergeDiff::FullCombined,
            )?;
            let selection = ShowDiff {
                style: HistoryDiff::None,
                paths: &[],
                similarity: rgit_core::SimilarityOptions {
                    history_renames: Some(false),
                    ..Default::default()
                },
                filter: None,
            };
            let mut combined = match ctx {
                Some(ctx) => CombinedHistory::with_context(&repo, ctx),
                None => CombinedHistory::new(&repo),
            };
            assert!(
                combined.pairs(&entries, &selection).is_err(),
                "case={case} merges={merges}: combined diff must reject invalid tree prefix"
            );
        }
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn wave25_merge_tree_failpoint_recovery_leaves_no_corrupt_objects() -> Result {
    if std::env::var_os("RGIT_W25_MT_FAILPOINT_CHILD").is_some() {
        let repo_path = Path::new(&std::env::var("RGIT_W25_MT_FAILPOINT_REPO")?).to_path_buf();
        let left = std::env::var("RGIT_W25_MT_FAILPOINT_LEFT")?;
        let right = std::env::var("RGIT_W25_MT_FAILPOINT_RIGHT")?;
        let repo = Repository::discover_scripting(&repo_path)?;
        let err = repo
            .merge_tree(
                BStr::new(left.as_bytes()),
                BStr::new(right.as_bytes()),
                None,
            )
            .err()
            .ok_or("merge_tree unexpectedly succeeded under object.before-publish failpoint")?;
        let mut cause: &(dyn std::error::Error + 'static) = &err;
        loop {
            if matches!(
                cause.downcast_ref::<rgit_core::Error>(),
                Some(rgit_core::Error::Injected("object.before-publish"))
            ) {
                return Ok(());
            }
            let Some(next) = cause.source() else {
                return Err(format!("unexpected error under failpoint: {err}").into());
            };
            cause = next;
        }
    }

    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &["init", "--bare", "-qb", "main", "--object-format", hash],
        )?;
        let mut stream = Vec::new();
        writeln!(
            stream,
            "commit refs/heads/main\nmark :1\ncommitter A <a@b.test> 1700000000 +0000\ndata 5\nbase\nM 100644 inline a.txt\ndata 2\n1\nM 100644 inline b.txt\ndata 2\n1\n"
        )?;
        writeln!(
            stream,
            "commit refs/heads/left\nmark :2\ncommitter A <a@b.test> 1700000060 +0000\ndata 5\nleft\nfrom :1\nM 100644 inline a.txt\ndata 2\n2\n"
        )?;
        writeln!(
            stream,
            "commit refs/heads/right\nmark :3\ncommitter A <a@b.test> 1700000120 +0000\ndata 6\nright\nfrom :1\nM 100644 inline b.txt\ndata 2\n3\n"
        )?;
        run_fast_import(root, &stream)?;
        git(root, &["repack", "-adf", "--window=0"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;

        let left_hex = git_stdout(root, &["rev-parse", "refs/heads/left"])?
            .trim()
            .to_owned();
        let right_hex = git_stdout(root, &["rev-parse", "refs/heads/right"])?
            .trim()
            .to_owned();

        let child = std::process::Command::new(std::env::current_exe()?)
            .args([
                "wave25_pathlog_merge_show::wave25_merge_tree_failpoint_recovery_leaves_no_corrupt_objects",
                "--exact",
            ])
            .env("RGIT_W25_MT_FAILPOINT_CHILD", "1")
            .env("RGIT_W25_MT_FAILPOINT_REPO", root)
            .env("RGIT_W25_MT_FAILPOINT_LEFT", &left_hex)
            .env("RGIT_W25_MT_FAILPOINT_RIGHT", &right_hex)
            .env("RGIT_FAILPOINT", "object.before-publish:error")
            .output()?;
        assert!(
            child.status.success(),
            "{hash}: failpoint child failed: {child:?}"
        );
        assert!(
            String::from_utf8_lossy(&child.stdout).contains("1 passed"),
            "{hash}: failpoint child did not run test: {child:?}"
        );

        // Object store must remain completely valid after aborted publish.
        git(root, &["fsck", "--strict"])?;

        // Clean retry must succeed and match black-box Git's tree OID.
        let repo = Repository::discover_scripting(root)?;
        let merged = repo.merge_tree(
            BStr::new(left_hex.as_bytes()),
            BStr::new(right_hex.as_bytes()),
            None,
        )?;
        assert!(merged.conflicts.is_empty(), "{hash}");
        let expected = git_stdout(root, &["merge-tree", "--write-tree", &left_hex, &right_hex])?
            .trim()
            .to_owned();
        assert_eq!(merged.id.to_string(), expected, "{hash}");
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}
