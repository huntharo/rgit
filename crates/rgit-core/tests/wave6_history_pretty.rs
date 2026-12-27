//! Fixed-prefix work budgets and independent ancestry sets for Linux history.
use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, Repository,
    history_filter::{FilterOptions, LineTrace},
    log_show::{Decorate, DecorationFilter, HistoryDiff, HistoryOptions, MergeDiff},
    ref_format::{Format, RefQuery, RefSource, SortKey},
    rev_list::RevListOptions,
    store::{hotpath_counters, reset_hotpath_counters},
};
use std::{io::Write, path::Path, process::Stdio};

fn options(walk: RevListOptions) -> HistoryOptions<'static> {
    HistoryOptions {
        walk,
        filters: FilterOptions::default(),
        paths: &[],
        diff: HistoryDiff::None,
        similarity: rgit_core::SimilarityOptions::default(),
        graph: false,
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
        abbreviation: None,
    }
}

fn build(root: &Path, edges: &[Vec<usize>]) -> Result<Repository> {
    git(root, &["init", "-qb", "main"])?;
    let mut stream = Vec::new();
    for (i, parents) in edges.iter().enumerate() {
        let name = format!("row{i}");
        write!(
            stream,
            "commit refs/heads/main\nmark :{}\ncommitter Test <test@example.invalid> {} +0000\ndata {}\n{name}\n",
            i + 1,
            1700000000 + i,
            name.len()
        )?;
        for (j, parent) in parents.iter().enumerate() {
            writeln!(
                stream,
                "{} :{}",
                if j == 0 { "from" } else { "merge" },
                parent + 1
            )?;
        }
        write!(
            stream,
            "M 100644 inline f\ndata {}\n{name}\n\nreset refs/tags/n{i}\nfrom :{}\n\n",
            name.len(),
            i + 1
        )?;
    }
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing stdin")?
        .write_all(&stream)?;
    assert!(child.wait()?.success());
    git(
        root,
        &["commit-graph", "write", "--reachable", "--changed-paths"],
    )?;
    Repository::discover(root).map_err(Into::into)
}

#[test]
fn bounded_walk_and_filtered_tag_work_ignore_old_history() -> Result {
    for size in [32, 64, 128, 512] {
        let dir = tempfile::tempdir()?;
        let edges: Vec<_> = (0usize..size)
            .map(|i| i.checked_sub(1).into_iter().collect())
            .collect();
        let repo = build(dir.path(), &edges)?;
        let trace = LineTrace::new(b"f".to_vec(), b"1,1")?;
        for ancestry in [true, false] {
            let mut query = options(RevListOptions {
                max_count: Some(3),
                ancestry_path: ancestry,
                ..Default::default()
            });
            let revision = if ancestry { "HEAD~6..HEAD" } else { "HEAD" };
            if !ancestry {
                query.line_trace = Some(&trace);
            }
            reset_hotpath_counters();
            let (rows, io) = rgit_core::measure_status_perf(|| {
                repo.history_with_diff_filter(
                    &[BStr::new(revision)],
                    query,
                    None,
                    None,
                    MergeDiff::Ordinary,
                )
            });
            let mut rows = rows?;
            let work = hotpath_counters();
            eprintln!(
                "depth={size} ancestry={ancestry} graph={} trees={}",
                work.graph_visited_nodes, io.tree_reads
            );
            assert_eq!(rows.len(), 3);
            assert!(
                (3..=6).contains(&work.graph_visited_nodes),
                "{size} {ancestry} {work:?}"
            );
            if ancestry {
                assert_eq!(io.tree_reads, 0);
            } else {
                assert!((1..=10).contains(&io.tree_reads), "{size} {io:?}");
            }
            let filter = DecorationFilter {
                include: vec![format!("tags/n{}", size - 1).into_bytes()],
                ..Default::default()
            };
            repo.decorate_filtered(&mut rows, Decorate::Short, &filter)?;
            assert_eq!(
                rows[0].decorations[0].label,
                format!("tag: n{}", size - 1).as_bytes()
            );
            assert!(rows[1].decorations.is_empty());
        }
        reset_hotpath_counters();
        let rows = repo.ref_rows(&RefQuery {
            source: RefSource::Tags,
            patterns: &[b"n[12]".to_vec()],
            sort: &[SortKey::parse("-v:refname")?],
            format: &Format::parse("%(refname:strip=2)")?,
            include_root: false,
            exclude: &[],
            start_after: None,
            quote: None,
            merged: &[],
            no_merged: &[],
            contains: &[],
            no_contains: &[],
            points_at: &[],
            ignore_case: false,
            count: None,
            config_directory: None,
            config_overrides: &[],
        })?;
        assert_eq!(rows, [b"n2", b"n1"]);
        let work = hotpath_counters();
        eprintln!("tags={size} matched reads={}", work.odb_commit_reads);
        assert_eq!(work.odb_commit_reads, 2, "{size} {work:?}");
    }
    Ok(())
}

#[test]
fn seeded_ranges_match_transitive_closure() -> Result {
    let mut edges = vec![Vec::<usize>::new()];
    let mut reachable = vec![1u64];
    let mut seed = 1063u32;
    for child in 1..48 {
        let mut parents = vec![child - 1];
        if child % 3 == 0 {
            parents[0] = child - 2;
        }
        if child % 5 == 0 {
            parents.push(child - 3);
        }
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        if child % 4 == 0 {
            parents.push(seed as usize % child);
        }
        parents.sort_unstable();
        parents.dedup();
        let mask = parents
            .iter()
            .fold(1u64 << child, |mask, &p| mask | reachable[p]);
        reachable.push(mask);
        edges.push(parents);
    }
    let dir = tempfile::tempdir()?;
    let repo = build(dir.path(), &edges)?;
    for bottom in [0, 4, 9, 15, 26, 35, 41, 46] {
        let range = format!("n{bottom}..HEAD");
        let rows = repo.history_with_diff_filter(
            &[BStr::new(&range)],
            options(RevListOptions {
                ancestry_path: true,
                ..Default::default()
            }),
            None,
            None,
            MergeDiff::Ordinary,
        )?;
        let expected: Vec<_> = (0..48)
            .rev()
            .filter(|&i| {
                i != bottom && reachable[47] & (1 << i) != 0 && reachable[i] & (1 << bottom) != 0
            })
            .map(|i| format!("row{i}"))
            .collect();
        let actual: Vec<_> = rows
            .iter()
            .map(|r| {
                String::from_utf8_lossy(&r.data)
                    .lines()
                    .last()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect();
        assert_eq!(actual, expected, "{range}");
    }
    Ok(())
}
