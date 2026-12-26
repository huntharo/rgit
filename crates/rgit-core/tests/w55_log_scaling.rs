//! Work-count growth probes for bounded logs (PWR-1009). No assertion depends on wall time.

use std::{io::Write, path::Path, process::Stdio};

use rgit_core::{
    BStr, Repository,
    history_filter::FilterOptions,
    log_show::{Decorate, HistoryDiff, HistoryOptions},
    rev_list::{Order, RevListOptions},
    store::{HotpathCounters, hotpath_counters, reset_hotpath_counters},
};

use crate::common::{Result, git, git_command};

const START: usize = 1_767_300_000;

fn import(root: &Path, stream: &[u8]) -> Result {
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing fast-import stdin")?
        .write_all(stream)?;
    assert!(child.wait()?.success());
    Ok(())
}

fn init() -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    git(dir.path(), &["init", "-qb", "main"])?;
    git(dir.path(), &["config", "gc.auto", "0"])?;
    Ok(dir)
}

/// Commits on `main` from `from` on. Every fifth merges a side branch that
/// left `main` ten commits earlier.
fn history(root: &Path, from: usize, commits: usize) -> Result {
    let mut stream = Vec::new();
    for commit in from..from + commits {
        let date = START + commit * 60;
        let merge = commit % 5 == 4 && commit >= from + 12;
        if merge {
            write!(
                stream,
                "commit refs/heads/side\ncommitter Test <test@example.invalid> {date} +0000\ndata 4\nside\nfrom :{}\n\n",
                commit - 9
            )?;
        }
        let message = format!("c{commit}");
        write!(
            stream,
            "commit refs/heads/main\nmark :{}\ncommitter Test <test@example.invalid> {date} +0000\ndata {}\n{message}\n",
            commit + 1,
            message.len()
        )?;
        if commit == from && from != 0 {
            stream.extend_from_slice(b"from refs/heads/main^0\n");
        }
        if merge {
            stream.extend_from_slice(b"merge refs/heads/side\n");
        }
        write!(
            stream,
            "M 100644 inline f\ndata {}\n{message}\n\n",
            message.len()
        )?;
    }
    import(root, &stream)
}

fn options<'a>(walk: RevListOptions, graph: bool) -> HistoryOptions<'a> {
    HistoryOptions {
        walk,
        filters: FilterOptions::default(),
        paths: &[],
        diff: HistoryDiff::None,
        similarity: rgit_core::SimilarityOptions::default(),
        graph,
        show_pulls: false,
        find_object: None,
        show_trees: false,
        pickaxe: None,
        pickaxe_regex: false,
        pickaxe_lines: None,
        line_trace: None,
        pickaxe_all: false,
        follow: false,
        decorate: Decorate::No,
        abbreviation: Some(12),
    }
}

fn log(root: &Path, options: &HistoryOptions<'_>, shown: usize) -> Result<HotpathCounters> {
    let repo = Repository::discover(root)?;
    reset_hotpath_counters();
    let entries = repo.history_filtered(&[BStr::new(b"main")], options)?;
    let work = hotpath_counters();
    assert_eq!(entries.len(), shown);
    Ok(work)
}

/// The commits a bounded log visits depend on `-n` and `--skip`, not on the
/// size of the history. Side branches reach ten commits back.
#[test]
fn bounded_graph_log_visits_do_not_grow_with_the_history() -> Result {
    const COUNT: usize = 30;
    for order in [Order::Default, Order::Date, Order::AuthorDate] {
        let mut visits = Vec::new();
        for commits in [1000, 2000, 8000] {
            let dir = init()?;
            history(dir.path(), 0, commits)?;
            git(dir.path(), &["commit-graph", "write", "--reachable"])?;
            let bounded = |skip| {
                let walk = RevListOptions {
                    max_count: Some(COUNT),
                    skip,
                    order,
                    ..RevListOptions::default()
                };
                log(dir.path(), &options(walk, true), COUNT)
            };
            let work = bounded(0)?;
            assert!(
                work.graph_visited_nodes <= COUNT + 40,
                "{commits}: {work:?}"
            );
            // The shown commits, and the ones whose author dates were compared.
            assert!(work.odb_commit_reads <= 3 * COUNT, "{commits}: {work:?}");
            let skipped = bounded(100)?;
            assert!(
                skipped.graph_visited_nodes <= COUNT + 100 + 40,
                "{commits}: {skipped:?}"
            );
            visits.push(work.graph_visited_nodes);
        }
        assert!(
            visits.windows(2).all(|pair| pair[0] == pair[1]),
            "{visits:?}"
        );
        if order == Order::Default {
            // The probe is not vacuous: an unbounded log visits everything.
            let dir = init()?;
            history(dir.path(), 0, 1000)?;
            git(dir.path(), &["commit-graph", "write", "--reachable"])?;
            let total = 1000 + (0..1000).filter(|n| n % 5 == 4 && *n >= 12).count();
            let work = log(dir.path(), &options(RevListOptions::default(), true), total)?;
            assert_eq!(work.graph_visited_nodes, total);
        }
    }
    Ok(())
}

/// New commits do not send the walk back to the whole history.
#[test]
fn commits_above_the_graph_keep_a_graph_log_bounded() -> Result {
    let mut visits = Vec::new();
    for commits in [1000, 4000] {
        let dir = init()?;
        history(dir.path(), 0, commits)?;
        git(dir.path(), &["commit-graph", "write", "--reachable"])?;
        history(dir.path(), commits, 8)?;
        let walk = RevListOptions {
            max_count: Some(30),
            ..RevListOptions::default()
        };
        let work = log(dir.path(), &options(walk, true), 30)?;
        assert!(work.graph_visited_nodes <= 70, "{commits}: {work:?}");
        assert!(work.odb_commit_reads <= 60, "{commits}: {work:?}");
        visits.push(work.graph_visited_nodes);
    }
    assert_eq!(visits[0], visits[1]);
    Ok(())
}

/// A range visits its own commits and those as new as its bottom.
#[test]
fn a_range_reads_only_as_far_as_its_bottom() -> Result {
    let mut visits = Vec::new();
    for commits in [1000, 4000] {
        let dir = init()?;
        history(dir.path(), 0, commits)?;
        git(dir.path(), &["commit-graph", "write", "--reachable"])?;
        let repo = Repository::discover(dir.path())?;
        reset_hotpath_counters();
        let entries = repo.history_filtered(
            &[BStr::new(b"main~20..main")],
            &options(RevListOptions::default(), true),
        )?;
        let work = hotpath_counters();
        assert!(entries.len() >= 20);
        assert!(work.graph_visited_nodes <= 80, "{commits}: {work:?}");
        visits.push((entries.len(), work.graph_visited_nodes));
    }
    assert_eq!(visits[0], visits[1]);
    Ok(())
}
