//! A fixed query window above a growing cold prefix.
use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, GraphLimits, Repository,
    history_filter::FilterOptions,
    log_show::{Decorate, HistoryDiff, HistoryOptions, MergeDiff},
    rev_list::{Order, RevListOptions},
    store::{hotpath_counters, reset_hotpath_counters},
};
use std::{io::Write, process::Stdio};

#[test]
fn bounded_windows_ignore_repository_depth() -> Result {
    for n in [64, 128, 256] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main"])?;
        let mut input = Vec::new();
        for i in 1..=n {
            let path = if i == 1 || i == n - 3 {
                "init/main.c"
            } else {
                "lib/index"
            };
            writeln!(
                input,
                "commit refs/heads/main\nmark :{i}\ncommitter A <a@a> {} +0000\ndata 1\nx\nM 100644 inline {path}\ndata 1\n{}\n",
                1700000000 + i,
                if i == 1 { 0 } else { 1 }
            )?;
        }
        writeln!(
            input,
            "commit refs/heads/side\ncommitter A <a@a> 1800000000 +0000\ndata 1\ny\nfrom :{}\n",
            n - 6
        )?;
        let mut child = git_command(root)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .spawn()?;
        child.stdin.take().ok_or("stdin")?.write_all(&input)?;
        assert!(child.wait()?.success());
        git(root, &["repack", "-adf", "--window=0"])?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;
        let repo = Repository::discover_history(root)?;
        let limits = GraphLimits {
            max_commits: 16,
            max_parent_links: 16,
        };
        let tips = [BStr::new(b"main"), BStr::new(b"side")];
        reset_hotpath_counters();
        assert_eq!(repo.independent_commits(&tips, limits)?.len(), 2);
        let work = hotpath_counters();
        assert_eq!(work.odb_commit_reads, 0, "{work:?}");
        assert!(work.graph_visited_nodes <= 8, "{work:?}");
        reset_hotpath_counters();
        let list = repo.rev_list(
            &[BStr::new(b"main...side")],
            &RevListOptions {
                left_right: true,
                ..Default::default()
            },
            limits,
        )?;
        assert_eq!(list.commits.len(), 7);
        let work = hotpath_counters();
        assert_eq!(work.odb_commit_reads, 0, "{work:?}");
        assert!((7..=8).contains(&work.graph_visited_nodes), "{work:?}");
        for order in [Order::Topo, Order::Date, Order::AuthorDate] {
            reset_hotpath_counters();
            let list = repo.rev_list(
                &tips[..1],
                &RevListOptions {
                    order,
                    max_count: Some(8),
                    ..Default::default()
                },
                limits,
            )?;
            assert_eq!(list.commits.len(), 8);
            let work = hotpath_counters();
            assert_eq!(work.graph_visited_nodes, 8, "{work:?}");
            assert!(work.odb_commit_reads <= 10, "{work:?}");
        }
        reset_hotpath_counters();
        let (page, io) = rgit_core::measure_status_perf(|| {
            repo.history_with_diff_filter(
                &tips[..1],
                HistoryOptions {
                    walk: RevListOptions {
                        max_count: Some(1),
                        ..Default::default()
                    },
                    filters: FilterOptions::default(),
                    paths: &[b"init/main.c".to_vec()],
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
                    decorate: Decorate::No,
                    abbreviation: None,
                },
                None,
                None,
                MergeDiff::Ordinary,
            )
        });
        assert_eq!(page?.len(), 1);
        assert!((2..=6).contains(&io.tree_reads), "{io:?}");
        let work = hotpath_counters();
        assert_eq!(work.graph_visited_nodes, 4, "{work:?}");
        assert!(work.odb_commit_reads <= 2, "{work:?}");
    }
    Ok(())
}
