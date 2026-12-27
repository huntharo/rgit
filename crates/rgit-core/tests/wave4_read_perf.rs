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
        writeln!(
            input,
            "reset refs/heads/topic/t{i:03}\nfrom :{}\n",
            2 * n - i
        )?;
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

        if n == 64 {
            // 64 * 63 distinct non-identity pairs share the same history,
            // exceeding the 2,048-pair batch limit.
            let multi = Format::parse(
                &(1..=n)
                    .map(|i| format!("%(ahead-behind:t{i:03})"))
                    .collect::<Vec<_>>()
                    .join(" "),
            )?;
            reset_hotpath_counters();
            let rows = repo.ref_rows(&RefQuery {
                format: &multi,
                ..query
            })?;
            let work = hotpath_counters();
            assert_eq!(rows.len(), n);
            for (i, row) in (1..=n).zip(rows) {
                let expected = (1..=n)
                    .map(|j| format!("{} {}", j.saturating_sub(i), i.saturating_sub(j)))
                    .collect::<Vec<_>>()
                    .join(" ");
                assert_eq!(row.as_slice(), expected.as_bytes());
            }
            assert!(work.graph_visited_nodes > n, "{work:?}");
            assert!(
                (n - 1..=n).contains(&work.divergence_coverage_positions),
                "{work:?}"
            );
        }

        // Grow the configuration along with the number of tracked refs.
        let mut config = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join(".git/config"))?;
        writeln!(
            config,
            "[remote \"origin\"]\n fetch = +refs/heads/*:refs/remotes/origin/*"
        )?;
        for i in 1..=n {
            writeln!(
                config,
                "[branch \"topic/t{i:03}\"]\n remote = origin\n merge = refs/heads/main"
            )?;
        }
        drop(config);
        git(
            dir.path(),
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        )?;
        git(dir.path(), &["pack-refs", "--all"])?;
        let repo = Repository::discover_history(dir.path())?;
        let tracking = Format::parse("%(upstream:track)")?;
        reset_hotpath_counters();
        let rows = repo.ref_rows(&RefQuery {
            patterns: &[b"refs/heads/topic".to_vec()],
            format: &tracking,
            ..query
        })?;
        let work = hotpath_counters();
        assert_eq!(rows.len(), n);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row.as_slice(), format!("[behind {}]", i + 1).as_bytes());
        }
        eprintln!(
            "track {n} entries {} visits {} reads {}",
            work.tracking_config_entries, work.graph_visited_nodes, work.packed_refs_reads
        );
        assert!(
            (2 * n..=16 * n + 32).contains(&work.tracking_config_entries)
                && work.packed_refs_reads <= 16
                && work.graph_visited_nodes <= n + 2
                && work.odb_opens <= 8,
            "{n} {work:?}"
        );
    }
    Ok(())
}

#[test]
fn bundle_named_tips_share_one_snapshot() -> Result {
    for n in [32, 64, 128] {
        let dir = chain(n)?;
        git(dir.path(), &["pack-refs", "--all"])?;
        let repo = Repository::discover_history(dir.path())?;
        let names: Vec<_> = (1..=n).map(|i| format!("t{i:03}").into_bytes()).collect();
        reset_hotpath_counters();
        let bundle = repo.create_bundle(&names)?;
        let work = hotpath_counters();
        let end = bundle
            .windows(2)
            .position(|w| w == b"\n\n")
            .ok_or("header")?;
        let header = std::str::from_utf8(&bundle[..end])?;
        assert_eq!(header.lines().count(), n + 1);
        for (i, line) in header.lines().skip(1).enumerate() {
            assert!(line.ends_with(&format!(" refs/tags/t{:03}", i + 1)));
        }
        eprintln!(
            "bundle {n} opens {} reads {}",
            work.odb_opens, work.packed_refs_reads
        );
        assert!(
            work.odb_opens <= 8 && work.packed_refs_reads <= 4,
            "{n} {work:?}"
        );
    }
    Ok(())
}
