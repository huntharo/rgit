//! PWR-1134. Grow the history behind a fixed positive prefix.
use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, GraphLimits, Repository, TreeSelection,
    rev_list::RevListOptions,
    store::{hotpath_counters, reset_hotpath_counters},
};
use std::{io::Write, process::Stdio};

#[test]
fn object_prefix_and_long_listing_bound_payload_reads() -> Result {
    for n in [32, 64, 128] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "--bare", "-qb", "main"])?;
        let mut child = git_command(root)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .spawn()?;
        let mut input = child.stdin.take().ok_or("stdin")?;
        for i in 0..n {
            writeln!(
                input,
                "commit refs/heads/main\ncommitter A <a@a> {} +0000\ndata 1\nx",
                1700000000 + i
            )?;
            if i == 0 {
                writeln!(input, "M 100644 inline cold/sub/file\ndata 4\ncold")?;
            }
            writeln!(input, "M 100644 inline hot\ndata 4\n{i:04}\n")?;
        }
        drop(input);
        assert!(child.wait()?.success());
        git(root, &["repack", "-adq"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;
        let repo = Repository::discover_history(root)?;
        reset_hotpath_counters();
        let list = repo.rev_list(
            &[BStr::new("HEAD")],
            &RevListOptions {
                max_count: Some(4),
                objects: true,
                object_ids_only: true,
                ..Default::default()
            },
            GraphLimits::default(),
        )?;
        let work = hotpath_counters();
        assert_eq!(list.commits.len(), 4);
        assert_eq!(list.objects.len(), 11);
        assert!(work.graph_visited_nodes <= 5, "{n} {work:?}");
        assert_eq!(work.rev_list_tree_reads, 6, "{work:?}");
        assert_eq!(work.rev_list_blob_reads, 0, "{work:?}");
        reset_hotpath_counters();
        let rows = repo.list_tree(
            BStr::new("HEAD"),
            &TreeSelection {
                recursive: true,
                long: true,
                ..Default::default()
            },
            &[],
        )?;
        let work = hotpath_counters();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.size == Some(4)));
        assert_eq!(work.odb_blob_reads, 0, "{work:?}");
        assert_eq!(work.header_lookups, 2, "{work:?}");

        // PWR-1138. Resolving the lower bound must not reopen the pack
        // catalog or scan the history behind a fixed first-parent cut.
        let expected = git(root, &["rev-list", "--first-parent", "HEAD~20..HEAD"])?;
        reset_hotpath_counters();
        let range = repo.rev_list(
            &[BStr::new("HEAD~20..HEAD")],
            &RevListOptions {
                first_parent: true,
                ..Default::default()
            },
            GraphLimits::default(),
        )?;
        let work = hotpath_counters();
        let actual: String = range
            .commits
            .iter()
            .map(|c| format!("{}\n", c.id))
            .collect();
        assert_eq!(actual.as_bytes(), expected.stdout);
        assert_eq!(work.pack_catalog_opens, 1, "{work:?}");
        assert_eq!(work.graph_visited_nodes, 20, "{work:?}");
    }
    Ok(())
}

#[test]
fn octopus_bisection_decodes_each_edge_a_bounded_number_of_times() -> Result {
    use rgit_core::rev_list::BisectMode;
    for n in [16, 32, 64] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "--bare", "-qb", "main"])?;
        let mut child = git_command(root)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .spawn()?;
        let mut input = child.stdin.take().ok_or("stdin")?;
        // Each octopus joins three children of the preceding merge.
        // Walking the shared ancestry again at each merge decodes O(n²)
        // EDGE records even when every commit is in the graph.
        for i in 0..=4 * n {
            let branch = ["main", "main", "one", "two"][i % 4];
            writeln!(
                input,
                "commit refs/heads/{branch}\nmark :{}\ncommitter A <a@a> {} +0000\ndata 1\nx",
                i + 1,
                1700000000 + i
            )?;
            if i != 0 {
                if i % 4 == 0 {
                    writeln!(input, "from :{}\nmerge :{}\nmerge :{i}", i - 2, i - 1)?;
                } else {
                    writeln!(input, "from :{}", i - i % 4 + 1)?;
                }
            }
            writeln!(input)?;
        }
        drop(input);
        assert!(child.wait()?.success());
        git(root, &["repack", "-adq"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;
        let repo = Repository::discover_history(root)?;
        reset_hotpath_counters();
        let list = repo.rev_list(
            &[BStr::new("HEAD")],
            &RevListOptions {
                bisect: Some(BisectMode::All),
                ..Default::default()
            },
            GraphLimits::default(),
        )?;
        let work = hotpath_counters();
        let scores = list.bisect.ok_or("missing bisection")?;
        assert_eq!(scores.total, 4 * n + 1);
        assert_eq!(scores.distances[&scores.revision], 2 * n);
        assert!(
            (n..=24 * n).contains(&work.graph_extra_edges),
            "{n} {work:?}"
        );
        let tip = git(root, &["rev-list", "--parents", "-1", "HEAD"])?;
        let ids: Vec<_> = std::str::from_utf8(&tip.stdout)?
            .split_whitespace()
            .collect();
        reset_hotpath_counters();
        let base = repo.merge_base(BStr::new(ids[1]), BStr::new(ids[2]), GraphLimits::default())?;
        let work = hotpath_counters();
        assert_eq!(
            base.ok_or("missing base")?.to_string(),
            std::str::from_utf8(&git(root, &["merge-base", ids[1], ids[2]])?.stdout)?.trim()
        );
        assert_eq!(work.pack_catalog_opens, 1, "{work:?}");
    }
    Ok(())
}
