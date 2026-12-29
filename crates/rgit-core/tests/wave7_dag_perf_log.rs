//! Deterministic work bounds for the Linux history queries.
use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, Repository,
    blame::BlameOptions,
    describe::DescribeOptions,
    history_filter::FilterOptions,
    log_show::{Decorate, HistoryDiff, HistoryOptions, MergeDiff},
    name_rev::NameRevOptions,
    rev_list::{Order, RevListOptions},
    store::{hotpath_counters, reset_hotpath_counters},
};
use std::{io::Write, path::Path, process::Stdio};

// A long mainline whose final merge also points below the requested
// interval. That side edge must not force inversion of the older graph.
fn build(root: &Path, n: usize) -> Result<Repository> {
    git(root, &["init", "-qb", "main"])?;
    let mut stream = Vec::new();
    for i in 1..=n {
        let text = format!("stable\n{i}\n");
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{i}\ncommitter A <a@a> {} +0000\ndata 1\nx",
            1700000000 + i
        )?;
        if i == n {
            writeln!(stream, "from :{}\nmerge :1", n - 1)?;
        }
        writeln!(stream, "M 100644 inline f\ndata {}\n{text}", text.len())?;
    }
    writeln!(
        stream,
        "reset refs/tags/v6.18\nfrom :1\n\nreset refs/tags/tip\nfrom :{n}\n"
    )?;
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("fast-import")?
        .write_all(&stream)?;
    assert!(child.wait()?.success());
    git(
        root,
        &["commit-graph", "write", "--reachable", "--changed-paths"],
    )?;
    Ok(Repository::discover_history(root)?)
}

fn options(count: usize, order: Order, diff: HistoryDiff) -> HistoryOptions<'static> {
    HistoryOptions {
        walk: RevListOptions {
            max_count: Some(count),
            order,
            ..Default::default()
        },
        filters: FilterOptions::default(),
        paths: &[],
        diff,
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
    }
}

#[test]
fn bounded_reverse_streaming_names_and_log_prefixes() -> Result {
    let mut totals = Vec::new();
    for n in [32, 64, 128, 320] {
        let dir = tempfile::tempdir()?;
        let repo = build(dir.path(), n)?;
        let head = repo.resolve(BStr::new(b"HEAD"))?;
        let prev = repo.resolve(BStr::new(b"HEAD~4"))?;
        reset_hotpath_counters();
        let blame = repo.blame_with_options(
            Some(BStr::new(b"HEAD~4..HEAD")),
            b"f",
            &BlameOptions {
                reverse: true,
                range: Some(1..=1),
                ..Default::default()
            },
        )?;
        assert_eq!(blame.origins[blame.lines[0].origin].id, head);
        let reverse = hotpath_counters();
        assert_eq!(reverse.graph_visited_nodes, 4, "{reverse:?}");
        assert!(
            reverse.graph_pruned_edges > 0 && reverse.odb_commit_reads <= 10,
            "{reverse:?}"
        );

        reset_hotpath_counters();
        let mut namer = repo.revision_namer(&NameRevOptions {
            tags: true,
            ..Default::default()
        })?;
        for _ in 0..n {
            assert_eq!(namer.name(head)?.as_deref(), Some(b"tags/tip".as_slice()));
            assert_eq!(namer.name(prev)?.as_deref(), Some(b"tags/tip~4".as_slice()));
        }
        let names = hotpath_counters();
        assert_eq!(names.graph_visited_nodes, 5, "{names:?}");
        assert!(
            names.graph_pruned_edges > 0 && names.odb_commit_reads <= 10,
            "{names:?}"
        );
        // Resume an earlier deferred tip exactly once.
        let old = repo.resolve(BStr::new(b"v6.18"))?;
        assert_eq!(namer.name(old)?.as_deref(), Some(b"tags/v6.18".as_slice()));
        assert_eq!(hotpath_counters().graph_visited_nodes, 6);
        let mut total = names.graph_visited_nodes + reverse.graph_visited_nodes;
        for order in [Order::Date, Order::Default] {
            reset_hotpath_counters();
            let rows = repo.history_with_diff_filter(
                &[BStr::new(b"tip")],
                options(3, order, HistoryDiff::None),
                None,
                None,
                MergeDiff::Ordinary,
            )?;
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[0].id, head);
            let work = hotpath_counters();
            assert!(work.odb_commit_reads <= 10, "{work:?}");
            total += work.odb_commit_reads;
        }
        totals.push(total);
    }
    assert!(
        totals[0] > 0 && totals.iter().all(|&v| v <= totals[0] * 2),
        "{totals:?}"
    );
    Ok(())
}

#[test]
fn tag_distance_and_split_merge_use_independent_parent_model() -> Result {
    let mut visits = Vec::new();
    for n in [32, 64, 128, 320] {
        let dir = tempfile::tempdir()?;
        let repo = build(dir.path(), n)?;
        let head = repo.resolve(BStr::new(b"HEAD"))?;
        reset_hotpath_counters();
        let text = repo.describe(
            None,
            &DescribeOptions {
                tags: true,
                long: true,
                abbrev: Some(10),
                patterns: &[BStr::new(b"v6.18*")],
                ..Default::default()
            },
        )?;
        assert_eq!(
            text,
            format!("v6.18-{}-g{}", n - 1, &head.to_string()[..10]).as_bytes()
        );
        let work = hotpath_counters();
        assert!(work.odb_commit_reads <= 6, "{work:?}");
        assert_eq!(work.graph_visited_nodes, n, "{work:?}");
        visits.push(work.graph_visited_nodes);

        let entries = repo.history_with_diff_filter(
            &[],
            options(1, Order::Default, HistoryDiff::NameStatus),
            None,
            None,
            MergeDiff::Separate,
        )?;
        assert_eq!(entries.len(), 2);
        for (entry, parent) in entries.iter().zip(["HEAD^1", "HEAD^2"]) {
            assert_eq!(entry.id, head);
            assert_eq!(
                entry.diff.from_parent,
                Some(repo.resolve(BStr::new(parent))?)
            );
            assert_eq!(entry.display_parents.len(), 2);
            assert_eq!(entry.files.len(), 1);
            assert_eq!(entry.files[0].path, b"f");
            assert_eq!(entry.files[0].status, b'M');
        }
    }
    assert!(visits[0] > 0 && visits[3] <= 10 * visits[0]);
    Ok(())
}

/// Independent transitive closure over generated parent lists. Query
/// interleaved generations, including commits unreachable from the tag.
#[test]
fn generated_forks_share_a_naming_frontier_and_count_unique_ancestors() -> Result {
    let runs = std::env::var("RGIT_MBT_RUNS").map_or(Ok(3), |s| s.parse::<u64>())?;
    for seed in 0..runs {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main"])?;
        let mut state = 0x74a0_4761_u64.wrapping_add(seed);
        let mut draw = |bound: usize| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            (state >> 32) as usize % bound
        };
        let mut input = Vec::new();
        let mut closure = [0u32; 32];
        for i in 0..32 {
            writeln!(
                input,
                "commit refs/heads/r{i}\nmark :{}\ncommitter A <a@a> {} +0000\ndata 1\nx",
                i + 1,
                1700000000 + i
            )?;
            closure[i] = 1 << i;
            if i == 0 {
                writeln!(input, "M 100644 inline f\ndata 7\nstable\n")?;
            } else {
                let a = draw(i);
                writeln!(input, "from :{}", a + 1)?;
                closure[i] |= closure[a];
                let b = draw(i);
                if a != b {
                    writeln!(input, "merge :{}", b + 1)?;
                    closure[i] |= closure[b];
                }
            }
            writeln!(input)?;
        }
        for (name, mark) in [("heads/main", 32), ("tags/tip", 32), ("tags/v6.18", 1)] {
            writeln!(input, "reset refs/{name}\nfrom :{mark}\n")?;
        }
        let mut child = git_command(root)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .spawn()?;
        child.stdin.take().ok_or("fast-import")?.write_all(&input)?;
        assert!(child.wait()?.success());
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;
        let repo = Repository::discover_history(root)?;
        let head = repo.resolve(BStr::new(b"main"))?;
        let mut names = repo.revision_namer(&NameRevOptions {
            tags: true,
            ..Default::default()
        })?;
        for j in 0..32 {
            let i = (31 + 19 * j) % 32;
            let label = format!("r{i}");
            let id = repo.resolve(BStr::new(&label))?;
            let reachable = closure[31] & (1 << i) != 0;
            let name = names.name(id)?;
            assert_eq!(name.is_some(), reachable, "seed {seed} node {i}");
            if let Some(name) = name {
                assert_eq!(repo.resolve(BStr::new(&name))?, id, "seed {seed} node {i}");
            }
            if j < 5 || i == 0 {
                let range = format!("r{i}..main");
                let result = repo.blame_with_options(
                    Some(BStr::new(&range)),
                    b"f",
                    &BlameOptions {
                        reverse: true,
                        ..Default::default()
                    },
                );
                if reachable {
                    let blame = result?;
                    assert_eq!(
                        blame.origins[blame.lines[0].origin].id, head,
                        "seed {seed} node {i}"
                    );
                } else {
                    assert!(matches!(
                        result,
                        Err(rgit_core::Error::UnsupportedHistory(_))
                    ));
                }
            }
        }
        let description = repo.describe(
            None,
            &DescribeOptions {
                tags: true,
                patterns: &[BStr::new(b"v6.18*")],
                abbrev: Some(10),
                ..Default::default()
            },
        )?;
        let distance = closure[31].count_ones() - 1;
        assert_eq!(
            description,
            format!("v6.18-{distance}-g{}", &head.to_string()[..10]).as_bytes(),
            "seed {seed}"
        );
    }
    Ok(())
}

#[test]
fn large_graph_named_pages_bypass_and_date_pages_tolerate_trailer_damage() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut stream = Vec::new();
    for i in 0..18_800 {
        writeln!(
            stream,
            "commit refs/heads/main\ncommitter A <a@a> {} +0000\ndata 1\nx\n",
            1_700_000_000 + i
        )?;
    }
    child
        .stdin
        .take()
        .ok_or("fast-import")?
        .write_all(&stream)?;
    assert!(child.wait()?.success());
    git(root, &["tag", "v6.18"])?;
    git(root, &["commit-graph", "write", "--reachable"])?;
    let file = root.join(".git/objects/info/commit-graph");
    assert!(file.metadata()?.len() >= 1024 * 1024);
    let repo = Repository::discover_history(root)?;
    let mut ids = Vec::new();
    for order in [Order::Default, Order::Date] {
        reset_hotpath_counters();
        let page = repo.history_with_diff_filter(
            &[BStr::new(b"v6.18")],
            options(5, order, HistoryDiff::None),
            None,
            None,
            MergeDiff::Ordinary,
        )?;
        let work = hotpath_counters();
        assert_eq!(page.len(), 5);
        assert!(work.pack_record_reads <= 12, "{work:?}");
        if order == Order::Default {
            assert_eq!(work.graph_visited_nodes, 0);
            ids.extend(page.iter().map(|entry| entry.id));
        } else {
            assert!((5..=6).contains(&work.graph_visited_nodes), "{work:?}");
            assert!(page.iter().map(|entry| entry.id).eq(ids.iter().copied()));
        }
    }
    // A trailer-only fault leaves the selected date page intact.
    let mut damaged = std::fs::read(&file)?;
    *damaged.last_mut().ok_or("empty graph")? ^= 1;
    std::fs::rename(&file, file.with_extension("saved"))?;
    std::fs::write(&file, damaged)?;
    let repo = Repository::discover_history(root)?;
    assert!(
        repo.history_with_diff_filter(
            &[BStr::new(b"v6.18")],
            options(5, Order::Date, HistoryDiff::None),
            None,
            None,
            MergeDiff::Ordinary,
        )?
        .iter()
        .map(|entry| entry.id)
        .eq(ids.iter().copied()),
        "date order changed under a trailer-only fault"
    );
    Ok(())
}

fn stale_graph(n: usize) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    build(root, 12)?;
    let mut stream = Vec::new();
    for i in 1..=n {
        writeln!(
            stream,
            "commit refs/heads/side\nmark :{i}\ncommitter A <a@a> {} +0000\ndata 1\nx",
            1700000100 + i
        )?;
        if i == 1 {
            writeln!(stream, "from refs/heads/main")?;
        }
        writeln!(stream)?;
    }
    writeln!(
        stream,
        "commit refs/heads/merged\ncommitter A <a@a> 1800000000 +0000\ndata 1\nm\nfrom refs/heads/main\nmerge :{n}\n"
    )?;
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("fast-import stdin")?
        .write_all(&stream)?;
    assert!(child.wait()?.success());
    git(root, &["tag", "close", "side~1"])?;
    // Count the same work whether or not fast-import unpacked a small pack.
    git(root, &["repack", "-ad"])?;
    Ok(dir)
}

#[test]
fn review_reverse_first_parent_skips_unindexed_side_branch() -> Result {
    for n in [32, 64, 128] {
        let dir = stale_graph(n)?;
        let repo = Repository::discover_history(dir.path())?;
        let expected = repo.resolve(BStr::new("merged"))?;
        reset_hotpath_counters();
        let result = repo.blame_with_options(
            Some(BStr::new("main..merged")),
            b"f",
            &BlameOptions {
                reverse: true,
                first_parent: true,
                ..Default::default()
            },
        )?;
        assert_eq!(result.origins[result.lines[0].origin].id, expected);
        let work = hotpath_counters();
        eprintln!(
            "blame side={n} packed={} reads={}",
            work.pack_record_reads, work.odb_commit_reads
        );
        assert!(
            (1..=16).contains(&work.pack_record_reads) && work.odb_commit_reads <= 16,
            "{work:?}"
        );
    }
    Ok(())
}

#[test]
fn review_describe_stops_near_tip_above_stale_graph() -> Result {
    for n in [32, 64, 128] {
        let dir = stale_graph(n)?;
        let repo = Repository::discover_history(dir.path())?;
        reset_hotpath_counters();
        let result = repo.describe(
            Some(BStr::new("side")),
            &DescribeOptions {
                tags: true,
                patterns: &[BStr::new("close")],
                ..Default::default()
            },
        )?;
        assert!(result.starts_with(b"close-1-g"));
        let work = hotpath_counters();
        eprintln!(
            "describe side={n} packed={} reads={}",
            work.pack_record_reads, work.odb_commit_reads
        );
        assert!(
            (1..=12).contains(&work.pack_record_reads) && work.odb_commit_reads <= 12,
            "{work:?}"
        );
    }
    Ok(())
}
