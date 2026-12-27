//! PWR-1036. Increase both the shared prefix and the number of distinct tips.
use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, Repository,
    ref_format::{Format, RefQuery, RefSource},
    store::{hotpath_counters, reset_hotpath_counters},
};
use std::{io::Write, process::Stdio};

fn chain(n: usize) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    git(dir.path(), &["init", "-qb", "main"])?;
    let mut child = git_command(dir.path())
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().ok_or("stdin")?;
    for i in 1..=2 * n {
        writeln!(
            input,
            "commit refs/heads/main\nmark :{i}\ncommitter A <a@a> {} +0000\ndata 1\nx\n",
            1700000000 + i
        )?;
    }
    for i in 1..=n {
        writeln!(input, "reset refs/tags/t{i:03}\nfrom :{}\n", 2 * n - i)?;
    }
    drop(input);
    assert!(child.wait()?.success());
    git(dir.path(), &["commit-graph", "write", "--reachable"])?;
    Ok(dir)
}

#[test]
fn shortlog_skips_the_shared_prefix() -> Result {
    for n in [32, 64, 128] {
        let dir = chain(n)?;
        let repo = Repository::discover_history(dir.path())?;
        for width in [6, n / 2] {
            let range = format!("HEAD~{width}..HEAD");
            reset_hotpath_counters();
            let rows = repo.shortlog(BStr::new(range.as_bytes()), true, true, true)?;
            let work = hotpath_counters();
            assert_eq!(rows[0].count, width);
            assert!(
                (width..=width + 2).contains(&work.graph_visited_nodes)
                    && work.odb_commit_reads <= 2 * width + 8,
                "{n} {width} {work:?}"
            );
        }
        // An unindexed linear range can prove its cut directly from
        // effective parent edges, without following the bottom to the root.
        git(dir.path(), &["config", "core.commitGraph", "false"])?;
        let repo = Repository::discover_history(dir.path())?;
        reset_hotpath_counters();
        let rows = repo.shortlog(BStr::new("HEAD~6..HEAD"), true, true, true)?;
        let work = hotpath_counters();
        assert_eq!(rows[0].count, 6);
        assert_eq!(work.graph_visited_nodes, 0);
        assert_eq!(work.odb_frontier_visits, 6);
        assert!(work.odb_commit_reads <= 26, "{n} {work:?}");
    }
    Ok(())
}

#[test]
fn distinct_refs_share_one_walk() -> Result {
    let format = Format::parse("%(ahead-behind:HEAD)")?;
    for n in [32, 64, 128] {
        let dir = chain(n)?;
        let repo = Repository::discover_history(dir.path())?;
        reset_hotpath_counters();
        let query = RefQuery {
            source: RefSource::All,
            patterns: &[b"refs/tags".to_vec()],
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
            sort: &[],
            count: None,
            format: &format,
            config_directory: None,
            config_overrides: &[],
        };
        let rows = repo.ref_rows(&query)?;
        let work = hotpath_counters();
        assert_eq!(rows.len(), n);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row.as_slice(), format!("0 {}", i + 1).as_bytes());
        }
        assert!(
            (n..=n + 2).contains(&work.graph_visited_nodes)
                && work.odb_commit_reads <= 2 * n + 8
                && work.odb_opens <= 8,
            "{n} {work:?}"
        );
        reset_hotpath_counters();
        let limited = repo.ref_rows(&RefQuery {
            count: Some(3),
            ..query
        })?;
        let work = hotpath_counters();
        assert_eq!(limited, &rows[..3]);
        assert_eq!(work.graph_visited_nodes, 3, "{n} {work:?}");
    }
    Ok(())
}
