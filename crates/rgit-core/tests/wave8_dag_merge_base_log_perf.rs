//! History depth grows independently of the range and the output page.
use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, GraphLimits, Repository,
    history_filter::FilterOptions,
    log_show::{Decorate, HistoryDiff, HistoryOptions, MergeDiff},
    rev_list::{Order, RevListOptions},
    store::{hotpath_counters, reset_hotpath_counters},
};
use std::{io::Write, path::Path, process::Stdio};

fn build(root: &Path, n: usize) -> Result<Repository> {
    git(root, &["init", "-qb", "main"])?;
    let mut stream = Vec::new();
    for i in 1..=n {
        let path = if i == 1 || i == n - 2 {
            "init/main.c"
        } else {
            "lib/other"
        };
        let data = i.to_string();
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{i}\ncommitter A <a@a> {} +0000\ndata 1\nx\nM 100644 inline {path}\ndata {}\n{data}\n",
            1700000000 + i,
            data.len()
        )?;
    }
    // The shortcut to :1 leaves one side live below the best base.
    // Following stale parents until it meets :1 costs the entire chain.
    for (branch, extra) in [("shortcut", "merge :1\n"), ("side", "")] {
        writeln!(
            stream,
            "commit refs/heads/{branch}\ncommitter A <a@a> 1800000000 +0000\ndata 1\ny\nfrom :{n}\n{extra}"
        )?;
    }
    // Several merge trees differ from their first parents outside init/.
    // A Bloom miss should skip their trees too.
    for i in 1..=8 {
        writeln!(
            stream,
            "commit refs/heads/main\ncommitter A <a@a> {} +0000\ndata 1\nz\nmerge :{}\nM 100644 inline lib/other\ndata 1\n{i}\n",
            1800000000 + i,
            n - i
        )?;
    }
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("stdin")?.write_all(&stream)?;
    assert!(child.wait()?.success());
    git(root, &["tag", "-am", "release", "v1", "HEAD~8"])?;
    // Each physical record is one logical read. A tree delta chain would
    // also charge its bases and make this depend on the pack heuristics.
    git(root, &["repack", "-adf", "--window=0"])?;
    git(
        root,
        &["commit-graph", "write", "--reachable", "--changed-paths"],
    )?;
    Ok(Repository::discover_history(root)?)
}

fn page(repo: &Repository, tip: &[u8], order: Order, paths: &[Vec<u8>], n: usize) -> Result {
    let entries = repo.history_with_diff_filter(
        &[BStr::new(tip)],
        HistoryOptions {
            walk: RevListOptions {
                order,
                max_count: Some(n),
                ..Default::default()
            },
            filters: FilterOptions::default(),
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
            decorate: Decorate::No,
            abbreviation: None,
        },
        None,
        None,
        MergeDiff::Ordinary,
    )?;
    assert_eq!(entries.len(), n);
    Ok(())
}

#[test]
fn constant_work_above_a_growing_prefix() -> Result {
    let mut totals = Vec::new();
    for n in [64, 128, 256, 640] {
        let dir = tempfile::tempdir()?;
        let repo = build(dir.path(), n)?;
        let base = repo.resolve(BStr::new(b"HEAD~8"))?;
        let limits = GraphLimits {
            max_commits: 24,
            max_parent_links: 40,
        };
        reset_hotpath_counters();
        let bases = repo.merge_bases(BStr::new(b"shortcut"), BStr::new(b"side"), limits)?;
        assert_eq!(bases, [base]);
        let merge = hotpath_counters();
        assert!(
            (1..=10).contains(&merge.pack_record_reads) && merge.odb_commit_reads <= 10,
            "{n} {merge:?}"
        );

        reset_hotpath_counters();
        let list = repo.rev_list(
            &[BStr::new(b"HEAD~8..HEAD")],
            &RevListOptions {
                first_parent: true,
                ..Default::default()
            },
            limits,
        )?;
        assert_eq!(list.commits.len(), 8);
        let first = hotpath_counters();
        assert!(
            (8..=9).contains(&first.graph_visited_nodes)
                && first.odb_commit_reads <= 12
                && first.pack_record_reads <= 14,
            "{n} {first:?}"
        );

        reset_hotpath_counters();
        let count = repo.rev_list_count(
            &[BStr::new(b"v1..HEAD")],
            &RevListOptions::default(),
            limits,
        )?;
        assert_eq!(count, Some(8));
        let range = hotpath_counters();
        assert!(
            (9..=18).contains(&range.graph_visited_nodes)
                && range.odb_commit_reads <= 2
                && range.pack_record_reads <= 3,
            "{n} {range:?}"
        );

        reset_hotpath_counters();
        page(&repo, b"shortcut", Order::Date, &[], 4)?;
        let date = hotpath_counters();
        assert!(
            date.graph_visited_nodes == 4 && (4..=6).contains(&date.pack_record_reads),
            "{n} {date:?}"
        );

        reset_hotpath_counters();
        let (result, io) = rgit_core::measure_status_perf(|| {
            page(
                &repo,
                b"HEAD",
                Order::Default,
                &[b"init/main.c".to_vec()],
                1,
            )
        });
        result?;
        assert!((2..=6).contains(&io.tree_reads), "{n} {io:?}");
        let path = hotpath_counters();
        assert_eq!(path.graph_visited_nodes, 11);
        assert!(
            path.odb_commit_reads <= 3 && path.pack_record_reads <= io.tree_reads + 3,
            "{n} {path:?}"
        );
        eprintln!(
            "n={n} merge records={} first records={} count rows={} date rows={} path trees={}",
            merge.pack_record_reads,
            first.pack_record_reads,
            range.graph_visited_nodes,
            date.graph_visited_nodes,
            io.tree_reads
        );
        totals.push(
            [merge, first, range, date, path]
                .iter()
                .map(|c| {
                    c.graph_visited_nodes
                        + c.pack_record_reads
                        + c.odb_commit_reads
                        + c.odb_tree_reads
                })
                .sum::<usize>(),
        );
    }
    assert!(
        totals[0] > 0 && totals.iter().all(|&x| x <= 2 * totals[0]),
        "{totals:?}"
    );
    Ok(())
}

#[test]
fn nearby_first_parent_endpoint_needs_no_graph_walk() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut input = std::io::BufWriter::new(child.stdin.take().ok_or("stdin")?);
    for i in 0..18_800 {
        writeln!(
            input,
            "commit refs/heads/main\ncommitter A <a@a> {} +0000\ndata 1\nx\n",
            1700000000 + i
        )?;
    }
    drop(input);
    assert!(child.wait()?.success());
    git(root, &["commit-graph", "write", "--reachable"])?;
    assert!(
        root.join(".git/objects/info/commit-graph")
            .metadata()?
            .len()
            >= 1024 * 1024
    );
    let repo = Repository::discover_history(root)?;
    for (range, width) in [("HEAD~50..HEAD", 50), ("HEAD~7..", 7)] {
        let expected = git(root, &["rev-list", "--first-parent", range])?;
        reset_hotpath_counters();
        let list = repo.rev_list(
            &[BStr::new(range)],
            &RevListOptions {
                first_parent: true,
                ..Default::default()
            },
            GraphLimits::default(),
        )?;
        let work = hotpath_counters();
        assert_eq!(
            list.commits
                .iter()
                .map(|c| format!("{}\n", c.id))
                .collect::<String>()
                .as_bytes(),
            expected.stdout
        );
        assert_eq!(work.graph_visited_nodes, width, "{work:?}");
        assert_eq!(work.odb_frontier_visits, 0, "{work:?}");
        assert!(work.pack_record_reads <= 6, "{work:?}");
    }
    Ok(())
}
