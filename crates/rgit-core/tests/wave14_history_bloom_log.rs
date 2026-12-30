//! Hold the output fixed while growing the gap between relevant changes.
use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, GraphLimits, Repository,
    history_filter::FilterOptions,
    log_show::{Decorate, HistoryDiff, HistoryOptions, MergeDiff},
    rev_list::{Order, RevListOptions},
    store::{hotpath_counters, reset_hotpath_counters},
};
use std::{io::Write, path::Path, process::Stdio};

fn fixture(root: &Path, n: usize) -> Result<Repository> {
    git(root, &["init", "-qb", "main"])?;
    let mut stream = Vec::new();
    for i in 0..=3 * n {
        writeln!(
            stream,
            "commit refs/heads/main\ncommitter Test <test@example.invalid> {} +0000\ndata 1\nx",
            1700000000 + i
        )?;
        writeln!(
            stream,
            "M 100644 inline noise\ndata {}\n{i}",
            i.to_string().len()
        )?;
        if i == 0 {
            writeln!(stream, "M 100644 inline original\ndata 6\nsource")?;
        }
        if i == n {
            writeln!(stream, "R original middle")?;
        }
        if i == 2 * n {
            writeln!(stream, "R middle final")?;
        }
        if i == n || i == 2 * n || i == 3 * n {
            let file = if i == 2 * n { "b" } else { "a" };
            writeln!(
                stream,
                "M 100644 inline tools/{file}\ndata {}\n{i}",
                i.to_string().len()
            )?;
        }
        writeln!(stream)?;
    }
    import(root, &stream)
}

fn import(root: &Path, stream: &[u8]) -> Result<Repository> {
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("stdin")?.write_all(stream)?;
    assert!(child.wait()?.success());
    git(
        root,
        &[
            "commit-graph",
            "write",
            "--split",
            "--reachable",
            "--changed-paths",
        ],
    )?;
    Ok(Repository::discover(root)?)
}

#[test]
fn bounded_topo_and_two_literal_paths() -> Result {
    for n in [32, 64, 128] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let repo = fixture(root, n)?;
        // The first page never visits the growing tail. Extending it
        // by one result crosses n unchanged commits with bounded tree I/O.
        for (topo, count) in [(true, 1), (true, 2), (false, 1), (false, 2)] {
            let mut args = vec!["rev-list", if count == 1 { "-1" } else { "-2" }];
            if topo {
                args.push("--topo-order");
            }
            args.extend(["HEAD", "--"]);
            let paths = if topo {
                vec!["tools"]
            } else {
                vec!["tools/a", "tools/b"]
            };
            args.extend(&paths);
            let expected = git(root, &args)?.stdout;
            let opts = RevListOptions {
                paths: paths.iter().map(|p| p.as_bytes().to_vec()).collect(),
                order: if topo { Order::Topo } else { Order::Default },
                max_count: Some(count),
                ..Default::default()
            };
            reset_hotpath_counters();
            let (rows, io) = rgit_core::measure_status_perf(|| {
                repo.rev_list(&[BStr::new("HEAD")], &opts, GraphLimits::default())
            });
            let rows = rows?;
            let work = hotpath_counters();
            let mut actual = Vec::new();
            for row in &rows.commits {
                writeln!(actual, "{}", row.id)?;
            }
            assert_eq!(actual, expected);
            assert_eq!(rows.commits.len(), count);
            let gap = if count == 1 { 0 } else { n };
            assert!(
                (gap + 1..=gap + 2).contains(&work.graph_visited_nodes),
                "{args:?} n={n} {work:?}"
            );
            assert!((1..=12).contains(&io.tree_reads), "{args:?} n={n} {io:?}");
        }
    }
    Ok(())
}

#[test]
fn follow_rekeys_after_each_rename() -> Result {
    for n in [32, 64, 128] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let repo = fixture(root, n)?;
        let paths = [b"final".to_vec()];
        let query = follow_query(&paths);
        reset_hotpath_counters();
        let (rows, io) = rgit_core::measure_status_perf(|| {
            repo.history_with_diff_filter(&[], query, None, None, MergeDiff::Ordinary)
        });
        let rows = rows?;
        let mut actual = Vec::new();
        for row in &rows {
            writeln!(actual, "{}", row.id)?;
        }
        assert_eq!(
            actual,
            git(root, &["log", "--format=%H", "--follow", "--", "final"])?.stdout
        );
        assert_eq!(rows.len(), 3);
        assert_eq!(hotpath_counters().graph_visited_nodes, 3 * n + 1);
        assert!((1..=16).contains(&io.tree_reads), "n={n} {io:?}");
    }
    Ok(())
}

fn follow_query(paths: &[Vec<u8>]) -> HistoryOptions<'_> {
    HistoryOptions {
        walk: RevListOptions::default(),
        filters: FilterOptions::default(),
        paths,
        diff: HistoryDiff::Stat,
        similarity: Default::default(),
        graph: false,
        show_pulls: false,
        find_object: None,
        show_trees: false,
        pickaxe: None,
        pickaxe_regex: false,
        pickaxe_lines: None,
        line_trace: None,
        pickaxe_all: false,
        follow: true,
        decorate: Decorate::No,
        abbreviation: None,
    }
}

#[test]
fn follow_does_not_open_trees_for_every_merge_lane() -> Result {
    for n in [16, 32, 64] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main"])?;
        let mut stream = Vec::new();
        for i in 0..=2 * n {
            let branch = if i % 2 == 0 { "main" } else { "side" };
            writeln!(
                stream,
                "commit refs/heads/{branch}\nmark :{}\ncommitter A <a@b.c> {} +0000\ndata 1\nx",
                i + 1,
                1700000000 + i
            )?;
            if i == 0 {
                writeln!(stream, "M 100644 inline final\ndata 4\nroot")?;
            } else if i % 2 == 1 {
                writeln!(stream, "from :{i}")?;
            } else {
                writeln!(stream, "from :{}\nmerge :{i}", i - 1)?;
            }
            writeln!(
                stream,
                "M 100644 inline noise\ndata {}\n{i}\n",
                i.to_string().len()
            )?;
        }
        let repo = import(root, &stream)?;
        reset_hotpath_counters();
        let (rows, io) = rgit_core::measure_status_perf(|| {
            repo.history_with_diff_filter(
                &[],
                follow_query(&[b"final".to_vec()]),
                None,
                None,
                MergeDiff::Ordinary,
            )
        });
        let rows = rows?;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            format!("{}\n", rows[0].id).as_bytes(),
            git(root, &["log", "--format=%H", "--follow", "--", "final"])?.stdout
        );
        assert_eq!(hotpath_counters().graph_visited_nodes, 2 * n + 1);
        assert!((1..=3).contains(&io.tree_reads), "n={n} {io:?}");
    }
    Ok(())
}

/// An inexact copy after two thousand size-compatible, unrelated blobs.
/// Verify candidate order and account for reads made on forked pack readers.
#[test]
fn large_copy_search_scores_each_blob_once() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    let mut stream = Vec::new();
    let commit = "commit refs/heads/main\ncommitter A <a@example.com> 1700000000 +0000\ndata 1\nx";
    writeln!(stream, "{commit}")?;
    for i in 0..2048 {
        let text = format!("unused candidate #{i:04}\nother contents\n");
        writeln!(
            stream,
            "M 100644 inline src/f{i:04}\ndata {}\n{text}",
            text.len()
        )?;
    }
    // The latest version shares only two of six lines with source.
    // An earlier version reaches the threshold exactly. Reusing the
    // first search must skip the unrelated files but still find source.
    for (name, lines) in [("source", "abcdef"), ("copy", "abcghi"), ("copy", "abjghi")] {
        let text = lines
            .chars()
            .map(|c| format!("{c}12345678\n"))
            .collect::<String>();
        if lines == "abjghi" {
            writeln!(stream, "\n{commit}\nD copy")?;
        }
        if name == "copy" {
            writeln!(stream, "\n{commit}")?;
        }
        writeln!(
            stream,
            "M 100644 inline {name}\ndata {}\n{text}",
            text.len()
        )?;
    }
    writeln!(stream)?;
    let repo = import(root, &stream)?;
    reset_hotpath_counters();
    let rows = repo.history_with_diff_filter(
        &[],
        follow_query(&[b"copy".to_vec()]),
        None,
        None,
        MergeDiff::Ordinary,
    )?;
    let work = hotpath_counters();
    let mut actual = Vec::new();
    for row in &rows {
        writeln!(actual, "{}", row.id)?;
    }
    assert_eq!(
        actual,
        git(root, &["log", "--format=%H", "--follow", "--", "copy"])?.stdout
    );
    assert_eq!(rows.len(), 4);
    assert!((2049..=2100).contains(&work.pack_record_reads), "{work:?}");
    Ok(())
}
