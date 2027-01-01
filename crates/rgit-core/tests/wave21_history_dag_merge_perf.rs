//! Work counts on packed histories. No timing assumptions or delta heuristics.
use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, GraphLimits, Repository,
    combined_diff::CombinedHistory,
    last_modified::LastModifiedOptions,
    log_show::{HistoryDiff, ShowDiff},
    measure_status_perf,
    rev_list::{Order, RevListOptions, take_walk_counts},
    store::{hotpath_counters, reset_hotpath_counters},
};
use std::{io::Write, path::Path, process::Stdio};

fn fixture(root: &Path, hash: &str, n: usize, merges: bool) -> Result<Repository> {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    fixture_with_stable(root, n, merges, 0)
}

fn fixture_with_stable(root: &Path, n: usize, merges: bool, stable: usize) -> Result<Repository> {
    let mut stream = Vec::new();
    for i in 1..=n {
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{i}\ncommitter A <a@a> {} +0000\ndata 1\nx",
            1700000000 + i
        )?;
        if merges && i > 2 {
            writeln!(stream, "merge :1")?;
        }
        if i == 1 {
            for f in 0..stable {
                writeln!(stream, "M 100644 inline stable/sub/f{f}\ndata 1\ns")?;
            }
            writeln!(
                stream,
                "M 100644 inline a/old\ndata 1\na\nM 100644 inline b/old\ndata 1\nb"
            )?;
        }
        writeln!(
            stream,
            "M 100644 inline a/hot\ndata {}\n{i}\n",
            i.to_string().len()
        )?;
    }
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("stdin")?.write_all(&stream)?;
    assert!(child.wait()?.success());
    git(root, &["repack", "-adf", "--window=0"])?;
    Ok(Repository::discover_history(root)?)
}

#[test]
fn one_peel_per_duplicate_tip_and_one_per_annotated_tag() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let repo = fixture(root, hash, 10, false)?;
        let tip = repo.resolve(BStr::new(b"HEAD"))?.to_string();
        for n in [10, 100] {
            let mut child = git_command(root)
                .args(["update-ref", "--stdin"])
                .stdin(Stdio::piped())
                .spawn()?;
            let mut input = child.stdin.take().ok_or("stdin")?;
            for i in 0..n {
                writeln!(input, "update refs/heads/b{i} {tip}")?;
            }
            drop(input);
            assert!(child.wait()?.success());
            take_walk_counts();
            let list = repo.rev_list(
                &[],
                &RevListOptions {
                    all: true,
                    ..Default::default()
                },
                GraphLimits::default(),
            )?;
            assert_eq!(list.commits.len(), 10);
            assert_eq!(take_walk_counts().0, 1, "{hash} {n}");
            // CLI selectors expand to full hex arguments. Exercise the
            // ordinary listing too, with no count-only shortcut.
            let roots = vec![BStr::new(&tip); n];
            let list = repo.rev_list(&roots, &RevListOptions::default(), GraphLimits::default())?;
            assert_eq!(list.commits.len(), 10);
            assert_eq!(take_walk_counts().0, 1);
        }
        git(root, &["tag", "-am", "tip", "v1"])?;
        let tag = repo.resolve(BStr::new(b"v1"))?.to_string();
        let id = repo.resolve(BStr::new(b"HEAD"))?;
        reset_hotpath_counters();
        let mut view = repo.abbreviations(Some(64))?;
        assert_eq!(view.abbreviate(id)?, tip);
        assert_eq!(hotpath_counters().odb_opens, 0);
        let short = view.abbreviate_to(id, Some(7))?;
        assert!(tip.starts_with(&short) && short.len() < tip.len());
        assert_eq!(hotpath_counters().odb_opens, 1);

        let negative = format!("^{tag}");
        let list = repo.rev_list(
            &[BStr::new(&tag), BStr::new(&negative)],
            &RevListOptions::default(),
            GraphLimits::default(),
        )?;
        assert!(list.commits.is_empty());
        assert_eq!(take_walk_counts().0, 1);
        let list = repo.rev_list(
            &[BStr::new(b"v1..v1")],
            &RevListOptions::default(),
            GraphLimits::default(),
        )?;
        assert!(list.commits.is_empty());
        assert_eq!(take_walk_counts().0, 1);
    }
    Ok(())
}

#[test]
fn bloom_follows_active_paths_and_pages_stay_sparse() -> Result {
    for hash in ["sha1", "sha256"] {
        for n in [100, 1000] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let repo = fixture(root, hash, n, false)?;
            git(
                root,
                &["commit-graph", "write", "--reachable", "--changed-paths"],
            )?;
            let first = git(root, &["rev-list", "--max-parents=0", "HEAD"])?;
            let first = std::str::from_utf8(&first.stdout)?.trim();
            reset_hotpath_counters();
            let (result, io) = measure_status_perf(|| {
                repo.last_modified(&LastModifiedOptions {
                    recursive: true,
                    ..Default::default()
                })
            });
            let rows = result?;
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[0].path, b"a/hot");
            assert!(rows[1..].iter().all(|row| row.commit.to_string() == first));
            let work = hotpath_counters();
            assert!(
                work.graph_visited_nodes >= n - 1
                    && io.tree_reads <= 12
                    && work.pack_record_reads <= 18,
                "{hash} {n} {work:?} {io:?}"
            );
            reset_hotpath_counters();
            let (entries, io) = measure_status_perf(|| {
                repo.history(
                    BStr::new(b"HEAD"),
                    50,
                    &[b"a/hot".to_vec()],
                    HistoryDiff::None,
                    false,
                )
            });
            let entries = entries?;
            let expected = git(root, &["rev-list", "-50", "HEAD", "--", "a/hot"])?;
            assert_eq!(
                entries
                    .iter()
                    .map(|e| format!("{}\n", e.id))
                    .collect::<String>()
                    .as_bytes(),
                expected.stdout
            );
            // The status counter covers the calling thread. The packed
            // record budget also includes speculative workers. With no
            // deltas the only records are 50 commits and their trees.
            assert!((1..=210).contains(&io.tree_reads), "{io:?}");
            let reads = hotpath_counters();
            assert!(
                (50..=260).contains(&reads.pack_record_reads),
                "{hash} {n} {reads:?}"
            );
            take_walk_counts();
            for order in [Order::Default, Order::Date] {
                let list = repo.rev_list(
                    &[BStr::new(b"HEAD")],
                    &RevListOptions {
                        first_parent: true,
                        order,
                        max_count: Some(5),
                        ..Default::default()
                    },
                    GraphLimits::default(),
                )?;
                assert_eq!(list.commits.len(), 5);
                assert_eq!(take_walk_counts().1, 0, "{hash} {n} {order:?}");
            }
        }
    }
    Ok(())
}

#[test]
fn first_page_combined_pairs_use_workers_without_graph() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        // Point readers are used only for indexes >= 64 KiB. A small
        // pack takes the independent serial path even with many cores.
        let repo = fixture(dir.path(), hash, 640, true)?;
        let entries = repo.history(BStr::new(b"HEAD"), 64, &[], HistoryDiff::None, false)?;
        let selection = ShowDiff {
            style: HistoryDiff::None,
            paths: &[],
            similarity: rgit_core::SimilarityOptions {
                history_renames: Some(false),
                ..Default::default()
            },
            filter: None,
        };
        reset_hotpath_counters();
        let batches = CombinedHistory::new(&repo)
            .pairs(&entries, &selection)?
            .ok_or("missing combined page")?;
        assert_eq!(batches.len(), 64);
        #[cfg(unix)]
        if std::thread::available_parallelism().is_ok_and(|n| n.get() > 1) {
            assert_eq!(hotpath_counters().patch_worker_pairs, 64);
        }
        let mut serial = CombinedHistory::new(&repo);
        for (entry, rows) in entries.iter().zip(batches) {
            let expected = serial.rows(entry, &selection)?;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].parents, expected[0].parents);
            assert_eq!(rows[0].result, expected[0].result);
        }
    }
    Ok(())
}

#[test]
fn three_distinct_roots_are_read_once_in_one_database() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        for name in ["base", "left", "right"] {
            if name != "base" {
                git(root, &["switch", "-qc", name, "main"])?;
            }
            std::fs::write(root.join(name), name)?;
            git(root, &["add", name])?;
            git(root, &["commit", "-qm", name])?;
        }
        git(root, &["repack", "-adf", "--window=0"])?;
        let expected = git(root, &["merge-tree", "--write-tree", "left", "right"])?;
        let repo = Repository::discover_history(root)?;
        for indexed in [false, true] {
            if indexed {
                git(root, &["commit-graph", "write", "--reachable"])?;
            }
            reset_hotpath_counters();
            let (result, io) = measure_status_perf(|| {
                repo.merge_tree(BStr::new(b"left"), BStr::new(b"right"), None)
            });
            assert_eq!(format!("{}\n", result?.id).as_bytes(), expected.stdout);
            assert_eq!(io.tree_reads, 3, "{hash} {indexed} {io:?}");
            assert_eq!(hotpath_counters().odb_opens, 1, "{hash} {indexed}");
        }
    }
    Ok(())
}

#[test]
fn named_merge_opens_one_reftable_snapshot() -> Result {
    use rgit_core::reftable::take_scan_io;
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(
            root,
            &[
                "init",
                "-qb",
                "main",
                "--ref-format=reftable",
                "--object-format",
                hash,
            ],
        )?;
        git(root, &["commit", "--allow-empty", "-qm", "base"])?;
        git(root, &["branch", "other"])?;
        git(root, &["pack-refs", "--all"])?;
        let repo = Repository::discover_history(root)?;
        take_scan_io();
        let id = repo.resolve(BStr::new(b"main"))?.to_string();
        let one = take_scan_io();
        assert!(one.opens > 0);
        // Subtract ref lookups common to both calls (e.g. replace refs).
        let hex = BStr::new(id.as_bytes());
        repo.merge_tree(hex, hex, Some(hex))?;
        let setup = take_scan_io();
        let main = BStr::new(b"main");
        repo.merge_tree(main, BStr::new(b"other"), Some(main))?;
        let combined = take_scan_io();
        assert_eq!(
            combined.opens,
            setup.opens + one.opens,
            "{hash} {one:?} {setup:?} {combined:?}"
        );
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn negative_directory_bloom_cost_is_independent_of_file_count() -> Result {
    for files in [10, 100, 1000] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-qb", "main"])?;
        let repo = fixture_with_stable(root, 100, false, files)?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;
        reset_hotpath_counters();
        let rows = repo.last_modified(&LastModifiedOptions {
            recursive: true,
            paths: vec![b"stable/".to_vec()],
            ..Default::default()
        })?;
        assert_eq!(rows.len(), files);
        let work = hotpath_counters();
        assert!(
            (99..=112).contains(&work.active_bloom_probes),
            "{files} {work:?}"
        );
    }
    Ok(())
}
