//! Bounded history queries on growing packed histories, PWR-1018.
use std::{io::Write, path::Path, process::Stdio};

use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, Error, GraphLimits, Repository,
    history_filter::FilterOptions,
    log_show::{Decorate, HistoryDiff, HistoryOptions},
    name_rev::NameRevOptions,
    rev_list::{Order, RevListOptions},
    store::{hotpath_counters, reset_hotpath_counters},
};

/// Side commits have newer author dates but older committer dates. The final
/// merge's parents share a long prefix that a limited query need never read.
fn dag(root: &Path, length: usize) -> Result {
    git(root, &["init", "-qb", "main"])?;
    let mut stream = Vec::new();
    for i in 1..=length {
        let date = 1_700_000_000 + i * 60;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{i}\ncommitter A <a@a> {date} +0000\ndata 1\nx\n"
        )?;
    }
    for i in 0..8 {
        let date = 1_700_000_000 + (length + i) * 60;
        for (branch, author, committer) in [("side", date + 10, date), ("main", date, date + 10)] {
            writeln!(
                stream,
                "commit refs/heads/{branch}\nauthor A <a@a> {author} +0000\ncommitter A <a@a> {committer} +0000\ndata 1\nx"
            )?;
            if i == 0 {
                writeln!(stream, "from :{length}")?;
            }
            writeln!(stream)?;
        }
    }
    writeln!(
        stream,
        "commit refs/heads/main\ncommitter A <a@a> 1800000000 +0000\ndata 1\nm\nmerge refs/heads/side\n"
    )?;
    import(root, &stream)?;
    git(root, &["tag", "tip"])?;
    git(root, &["commit-graph", "write", "--reachable"])?;
    Ok(())
}

fn import(root: &Path, stream: &[u8]) -> Result {
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("no stdin")?.write_all(stream)?;
    assert!(child.wait()?.success());
    Ok(())
}

#[test]
fn bounded_frontiers_are_independent_of_the_shared_prefix() -> Result {
    for n in [128, 256, 512] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        dag(root, n)?;
        let repo = Repository::discover_history(root)?;
        let tips = [BStr::new(b"main")];
        let expected = git(
            root,
            &[
                "rev-list",
                "--author-date-order",
                "--max-count=7",
                "--skip=2",
                "main",
            ],
        )?;
        reset_hotpath_counters();
        let list = repo.rev_list(
            &tips,
            &RevListOptions {
                order: Order::AuthorDate,
                max_count: Some(7),
                skip: 2,
                ..Default::default()
            },
            GraphLimits {
                max_commits: 32,
                max_parent_links: 40,
            },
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
        assert!(
            (9..=20).contains(&work.graph_visited_nodes) && work.odb_commit_reads <= 24,
            "{n}: {work:?}"
        );

        // A range should stop at its bottom even with a long tail behind
        // that bottom. Exercise caller limits independently of -n.
        let range = [BStr::new(b"main~5..main")];
        let bounded = RevListOptions {
            order: Order::AuthorDate,
            max_count: Some(4),
            reverse: true,
            ..Default::default()
        };
        let list = repo.rev_list(
            &range,
            &bounded,
            GraphLimits {
                max_commits: 32,
                max_parent_links: 40,
            },
        )?;
        let expected = git(
            root,
            &[
                "rev-list",
                "--author-date-order",
                "--reverse",
                "-n",
                "4",
                "main~5..main",
            ],
        )?;
        assert_eq!(
            list.commits
                .iter()
                .map(|c| format!("{}\n", c.id))
                .collect::<String>()
                .as_bytes(),
            expected.stdout,
        );
        assert!(matches!(
            repo.rev_list(
                &tips,
                &bounded,
                GraphLimits {
                    max_commits: 1,
                    max_parent_links: 40
                }
            ),
            Err(Error::GraphLimit {
                resource: "commits",
                ..
            })
        ));

        let options = HistoryOptions {
            walk: RevListOptions {
                simplify_merges: true,
                max_count: Some(7),
                ..Default::default()
            },
            filters: FilterOptions::default(),
            paths: &[],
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
            abbreviation: Some(12),
        };
        reset_hotpath_counters();
        let entries = repo.history_filtered(&tips, &options)?;
        let work = hotpath_counters();
        assert_eq!(entries.len(), 7);
        assert!(
            (7..=20).contains(&work.graph_visited_nodes) && work.odb_commit_reads <= 12,
            "{n}: {work:?}"
        );

        let target = repo.resolve(BStr::new(b"main~4"))?;
        reset_hotpath_counters();
        let names = repo.revision_names_for(&NameRevOptions::default(), &[target])?;
        let work = hotpath_counters();
        assert_eq!(
            names.name(target).as_deref(),
            Some(b"tags/tip~4".as_slice())
        );
        assert!(
            work.odb_commit_reads <= 24
                && (5..=20).contains(&work.graph_visited_nodes)
                && work.graph_pruned_edges > 0,
            "{n}: {work:?}"
        );
        assert_eq!(entries[0].id, repo.resolve(BStr::new(b"main"))?);
    }
    Ok(())
}

/// A slow independent model removes one leaf at a time. The author dates
/// are a permutation, so the maximum among the remaining leaves is unique.
#[test]
fn author_prefix_agrees_with_leaf_removal_on_skewed_dags() -> Result {
    use std::collections::BTreeSet;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    let author = |i: usize| 1_700_000_000 + (i * 37) % 97;
    let mut edges = Vec::new();
    let mut stream = Vec::new();
    for i in 0..80 {
        writeln!(
            stream,
            "commit refs/heads/node{i}\nmark :{}\nauthor A <a@a> {} +0000\ncommitter C <c@c> {} +0000\ndata 1\nx",
            i + 1,
            author(i),
            1_700_000_000 + (i * 61) % 83
        )?;
        let mut parents = Vec::new();
        if i > 0 {
            let parent = if i % 5 == 0 { i - 4 } else { i - 1 };
            writeln!(stream, "from :{}", parent + 1)?;
            parents.push(parent);
            if i % 5 == 1 && i > 1 {
                writeln!(stream, "merge :{}", i - 1)?;
                parents.push(i - 2);
            }
        }
        writeln!(stream)?;
        edges.push(parents);
    }
    import(root, &stream)?;
    git(root, &["commit-graph", "write", "--reachable"])?;
    let repo = Repository::discover_history(root)?;
    for tip in [36usize, 61, 79] {
        let mut remaining = BTreeSet::new();
        let mut pending = vec![tip];
        while let Some(i) = pending.pop() {
            if remaining.insert(i) {
                pending.extend(edges[i].iter().copied());
            }
        }
        let mut order = Vec::new();
        while !remaining.is_empty() {
            let leaf = remaining
                .iter()
                .copied()
                .filter(|i| remaining.iter().all(|&j| !edges[j].contains(i)))
                .max_by_key(|&i| author(i))
                .ok_or("no leaf")?;
            order.push(1_700_000_000 + (leaf * 61) % 83);
            remaining.remove(&leaf);
        }
        for limit in [1, 3, 7, 23, 80] {
            let selected = repo.rev_list(
                &[BStr::new(&format!("node{tip}"))],
                &RevListOptions {
                    order: Order::AuthorDate,
                    max_count: Some(limit),
                    ..Default::default()
                },
                GraphLimits::default(),
            )?;
            let times: Vec<_> = selected.commits.iter().map(|c| c.time as usize).collect();
            assert_eq!(
                times,
                order[..limit.min(order.len())],
                "tip={tip}, limit={limit}"
            );
        }
    }
    Ok(())
}
