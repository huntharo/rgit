//! PWR-1040. Scale the old history, number of refs and unrelated trees together.
use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, GraphLimits, Repository,
    mailmap::{Contact, Mailmap},
    ref_format::{Format, RefQuery, RefSource},
    rev_list::{ObjectFilter, RevListOptions},
    store::{hotpath_counters, reset_hotpath_counters},
};
use std::{io::Write, process::Stdio};

fn history(n: usize) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "--bare", "-b", "main"])?;
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().ok_or("stdin")?;
    for i in 1..=2 * n {
        writeln!(
            input,
            "commit refs/heads/main\nmark :{i}\ncommitter A <a@a> {} +0000\ndata 1\nx",
            1700000000 + i
        )?;
        if i == 1 {
            let map = "B <b@b> <a@a>\n";
            writeln!(input, "M 100644 inline .mailmap\ndata {}\n{map}", map.len())?;
            for j in 0..n {
                for k in 0..8 {
                    writeln!(input, "M 100644 inline cold/{j}/f{k}\ndata 8\n{j:04}{k:04}")?;
                }
            }
        }
        writeln!(input, "M 100644 inline hot/file\ndata 8\n{i:08}\n")?;
    }
    for i in 1..=n {
        writeln!(input, "reset refs/tags/t{i:03}\nfrom :{}\n", n + i)?;
    }
    drop(input);
    assert!(child.wait()?.success());
    git(root, &["commit-graph", "write", "--reachable"])?;
    Ok(dir)
}

#[test]
fn bare_mailmap_uses_one_tree_and_blob() -> Result {
    for n in [16, 32, 64] {
        let dir = history(n)?;
        let repo = Repository::discover_history(dir.path())?;
        reset_hotpath_counters();
        let map = Mailmap::from_config(&repo, dir.path(), &[], None, None)?;
        assert_eq!(map.resolve(Contact::from_argument(b"<a@a>")).email, b"b@b");
        let w = hotpath_counters();
        assert_eq!(
            (w.odb_tree_reads, w.odb_blob_reads, w.pack_verifies),
            (1, 1, 0),
            "{n} {w:?}"
        );
    }
    Ok(())
}

#[test]
fn ranged_objects_only_expand_changed_positive_trees() -> Result {
    for n in [16, 32, 64] {
        let dir = history(n)?;
        let repo = Repository::discover_history(dir.path())?;
        for (filter, count, blobs) in [
            (None, 3, 1),
            (Some(ObjectFilter::BlobNone), 2, 0),
            // A conventional pack needs one verified read of the excluded blob.
            (Some(ObjectFilter::BlobLimit(8)), 2, 1),
            (Some(ObjectFilter::TreeDepth(0)), 0, 0),
        ] {
            reset_hotpath_counters();
            let (list, counters) = rgit_core::measure_status_perf(|| {
                repo.rev_list(
                    &[BStr::new("HEAD~1..HEAD")],
                    &RevListOptions {
                        objects: true,
                        filter,
                        ..Default::default()
                    },
                    GraphLimits::default(),
                )
            });
            let list = list?;
            let w = hotpath_counters();
            assert_eq!((list.commits.len(), list.objects.len()), (1, count));
            assert_eq!(w.rev_list_blob_reads, blobs, "{n} {w:?}");
            // Global duplicate suppression needs the boundary tree IDs once.
            // On the positive side only the root and hot/ are read.
            let trees = if count == 0 { 0 } else { n + 5 };
            assert_eq!(
                w.rev_list_tree_reads,
                if count == 0 { 0 } else { 2 },
                "{n} {w:?}"
            );
            assert_eq!(counters.tree_reads, trees, "{n} {w:?}");
            assert!(
                (1..=2).contains(&w.graph_visited_nodes) && w.odb_commit_reads <= 8,
                "{n} {w:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn filters_share_ancestry_across_distinct_tag_tips() -> Result {
    let format = Format::parse("%(refname)")?;
    for n in [16, 32, 64] {
        let dir = history(n)?;
        let repo = Repository::discover_history(dir.path())?;
        let end = format!("t{:03}", n / 2);
        let target = [BStr::new(&end)];
        for (merged, contains, expected, budget) in [
            (&target[..], &[][..], n / 2, 3 * n / 2),
            (&[][..], &target[..], n / 2 + 1, n + 1),
        ] {
            reset_hotpath_counters();
            let rows = repo.ref_rows(&RefQuery {
                source: RefSource::Tags,
                patterns: &[],
                include_root: false,
                exclude: &[],
                start_after: None,
                quote: None,
                merged,
                no_merged: &[],
                contains,
                no_contains: &[],
                points_at: &[],
                ignore_case: false,
                sort: &[],
                count: None,
                format: &format,
                config_directory: None,
                config_overrides: &[],
            })?;
            let w = hotpath_counters();
            assert_eq!(rows.len(), expected);
            assert!((1..=budget).contains(&w.graph_visited_nodes), "{n} {w:?}");
            // Validate all n ref targets, HEAD and the filter argument,
            // then just the indexed entry points, never the entire prefix.
            let reads = n + 2 + if contains.is_empty() { 1 } else { n };
            assert!(
                w.pack_record_reads <= reads && w.pack_verifies == 0,
                "{n} {w:?}"
            );
            if !contains.is_empty() {
                assert!(w.graph_pruned_edges >= n / 2 - 1, "{n} {w:?}");
            }
        }
    }
    Ok(())
}
