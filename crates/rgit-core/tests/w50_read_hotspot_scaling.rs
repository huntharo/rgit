//! Work-count growth probes for graph counts, blame, refs and diff alignment.
//!
//! Each probe measures the same operation at `n`, `2n` and `4n` and bounds
//! the deterministic counters, so no assertion depends on wall time.

use std::{fs, io::Write, path::Path, process::Stdio};

use rgit_core::{
    BStr, GraphLimits, Repository,
    log_show::HistoryDiff,
    ref_format::{Format, RefQuery, RefSource},
    rev_list::RevListOptions,
    store::{HotpathCounters, hotpath_counters, reset_hotpath_counters},
};

use crate::common::{Result, git, git_command};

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

/// `commits` on `main`, every tenth a merge of a one-commit side branch.
fn history(root: &Path, from: usize, commits: usize) -> Result {
    let mut stream = Vec::new();
    for commit in from..from + commits {
        let date = 1_767_300_000 + commit * 60;
        if commit % 10 == 9 {
            write!(
                stream,
                "commit refs/heads/side\ncommitter Test <test@example.invalid> {date} +0000\ndata 4\nside\nfrom refs/heads/main\n\n"
            )?;
        }
        let message = format!("c{commit}");
        write!(
            stream,
            "commit refs/heads/main\ncommitter Test <test@example.invalid> {date} +0000\ndata {}\n{message}\n",
            message.len()
        )?;
        if commit == from && from != 0 {
            // A later import continues the branch the first one wrote.
            stream.extend_from_slice(b"from refs/heads/main^0\n");
        }
        if commit % 10 == 9 {
            stream.extend_from_slice(b"merge refs/heads/side\n");
        }
        stream.push(b'\n');
    }
    import(root, &stream)
}

fn count(root: &Path, expected: usize) -> Result<HotpathCounters> {
    let repo = Repository::discover(root)?;
    reset_hotpath_counters();
    let counted = repo.rev_list_count(
        &[BStr::new(b"HEAD")],
        &RevListOptions::default(),
        GraphLimits::default(),
    )?;
    let work = hotpath_counters();
    assert_eq!(counted, Some(expected));
    Ok(work)
}

/// A covered count reads no commit through the object database, whatever
/// the history size. This spans the size at which verification moves
/// beside the walk. Commits above the graph are read by the tip walk alone
/// (`rev_list::tests::graph_walk_decodes_only_uncovered_commits` counts
/// them), so the database counters stay flat there too.
#[test]
fn graph_count_reads_no_commit_at_any_size() -> Result {
    for commits in [1500, 3000, 6000] {
        let dir = init()?;
        let root = dir.path();
        history(root, 0, commits)?;
        git(root, &["commit-graph", "write", "--reachable"])?;
        let expected = commits + commits / 10;
        let covered = count(root, expected)?;
        history(root, commits, 20)?;
        let above = count(root, expected + 22)?;
        for work in [covered, above] {
            assert_eq!(work.odb_commit_reads, 0, "{commits}: {work:?}");
            assert_eq!(work.object_reads, 0, "{commits}: {work:?}");
            // Resolving `HEAD` to a commit reads its one record.
            assert!(work.pack_record_reads <= 1, "{commits}: {work:?}");
        }
    }
    Ok(())
}

/// A nested file that changes rarely, under a directory that changes in
/// every commit. Blame resolves `depth` trees per commit, in the serial
/// walk or in its look-ahead, and never both.
#[test]
fn nested_blame_tree_scans_grow_linearly() -> Result {
    const PATH: &str = "one/two/three/file.txt";
    let mut scans = Vec::new();
    for commits in [1100, 2200, 4400] {
        let dir = init()?;
        let root = dir.path();
        let mut stream = Vec::new();
        let mut lines: Vec<String> = (0..16).map(|line| format!("line {line}")).collect();
        for commit in 0..commits {
            let message = format!("c{commit}");
            write!(
                stream,
                "commit refs/heads/main\ncommitter Test <test@example.invalid> {} +0000\ndata {}\n{message}\n",
                1_767_300_000 + commit * 60,
                message.len()
            )?;
            if commit % 100 == 0 {
                lines[(commit / 100) % 16] = format!("edit {commit}");
                let text = lines
                    .iter()
                    .map(|line| format!("{line}\n"))
                    .collect::<String>();
                write!(
                    stream,
                    "M 100644 inline {PATH}\ndata {}\n{text}",
                    text.len()
                )?;
            }
            let noise = format!("{commit}\n");
            write!(
                stream,
                "M 100644 inline one/two/three/noise.txt\ndata {}\n{noise}\n",
                noise.len()
            )?;
        }
        import(root, &stream)?;
        git(root, &["commit-graph", "write", "--reachable"])?;
        let repo = Repository::discover(root)?;
        reset_hotpath_counters();
        let blame = repo.blame(Some(BStr::new(b"HEAD")), PATH.as_bytes(), None)?;
        let work = hotpath_counters();
        assert_eq!(blame.lines.len(), 16);
        // Four path components per commit, with slack for the boundary
        // rows that a look-ahead worker and its neighbor both resolve.
        assert!(
            work.blame_tree_scans <= commits * 4 + 64,
            "{commits}: {work:?}"
        );
        scans.push(work.blame_tree_scans);
    }
    eprintln!("nested blame tree scans {scans:?}");
    assert!(scans[1] <= scans[0] * 2 + 64, "{scans:?}");
    assert!(scans[2] <= scans[0] * 4 + 64, "{scans:?}");
    Ok(())
}

fn query<'a>(format: &'a Format, patterns: &'a [Vec<u8>]) -> RefQuery<'a> {
    RefQuery {
        source: RefSource::All,
        patterns,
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
        format,
        config_directory: None,
        config_overrides: &[],
    }
}

/// Listing refs opens the pack catalog once and reads each ref's object a
/// bounded number of times, whether the refs are packed or loose.
#[test]
fn ref_listing_work_is_linear_in_refs() -> Result {
    let format = Format::parse("%(refname) %(objecttype) %(objectname) %(*objectname)")?;
    let mut rows = Vec::new();
    for packed in [true, false] {
        let mut reads = Vec::new();
        for refs in [40, 80, 160] {
            let dir = init()?;
            let root = dir.path();
            history(root, 0, 8)?;
            let mut stream = Vec::new();
            for nth in 0..refs / 2 {
                writeln!(
                    stream,
                    "reset refs/heads/b{nth:04}\nfrom refs/heads/main~{}\n",
                    nth % 8
                )?;
                write!(
                    stream,
                    "tag t{nth:04}\nfrom refs/heads/main~{}\ntagger Test <test@example.invalid> 1767300000 +0000\ndata 3\ntag\n",
                    nth % 8
                )?;
            }
            import(root, &stream)?;
            if packed {
                git(root, &["pack-refs", "--all"])?;
                assert!(!root.join(".git/refs/tags/t0000").exists());
            } else {
                assert!(fs::metadata(root.join(".git/refs/tags/t0000"))?.is_file());
            }
            git(root, &["repack", "-adq"])?;
            let expected = git(
                root,
                &[
                    "for-each-ref",
                    "--format=%(refname) %(objecttype) %(objectname) %(*objectname)",
                ],
            )?
            .stdout;
            let repo = Repository::discover(root)?;
            reset_hotpath_counters();
            let listed = repo.ref_rows(&query(&format, &[]))?;
            let work = hotpath_counters();
            let mut text = Vec::new();
            for row in listed {
                text.extend_from_slice(&row);
                text.push(b'\n');
            }
            assert_eq!(text, expected, "packed={packed} refs={refs}");
            assert!(work.pack_catalog_opens <= 2, "refs={refs}: {work:?}");
            // `main` and `side` are listed beside the generated refs.
            let total = refs + 2;
            assert!(
                work.object_reads + work.header_lookups <= total * 4,
                "packed={packed} refs={refs}: {work:?}"
            );
            reads.push(work.object_reads + work.header_lookups);
        }
        assert!(reads[2] <= reads[0] * 4 + 16, "packed={packed}: {reads:?}");
        rows.push(reads);
    }
    eprintln!("ref listing object work [packed, loose] {rows:?}");
    Ok(())
}

/// A short log reads the commits it prints and the parents it must compare
/// their dates with. The length of the history does not matter.
#[test]
fn bounded_log_work_ignores_history_length() -> Result {
    const SHOWN: usize = 50;
    for graph in [false, true] {
        let mut reads = Vec::new();
        for commits in [500, 1000, 2000] {
            let dir = init()?;
            let root = dir.path();
            history(root, 0, commits)?;
            if graph {
                git(root, &["commit-graph", "write", "--reachable"])?;
            }
            let repo = Repository::discover(root)?;
            reset_hotpath_counters();
            let entries = repo.history(BStr::new(b"HEAD"), SHOWN, &[], HistoryDiff::None, false)?;
            let work = hotpath_counters();
            assert_eq!(entries.len(), SHOWN);
            // Merges put a side commit beside the first-parent chain.
            assert!(
                work.odb_commit_reads <= SHOWN + 4,
                "graph={graph} {commits}: {work:?}"
            );
            reads.push(work.odb_commit_reads);
        }
        assert!(
            reads.iter().all(|&n| n == reads[0]),
            "graph={graph}: {reads:?}"
        );
    }
    Ok(())
}

/// Listing one directory of refs examines only its own refs' objects.
#[test]
fn one_directory_of_refs_costs_the_same_in_any_repository() -> Result {
    let format = Format::parse("%(refname) %(objecttype) %(objectname)")?;
    for storage in ["packed", "loose"] {
        let mut reads = Vec::new();
        for groups in [10, 20, 40] {
            let dir = init()?;
            let root = dir.path();
            history(root, 0, 8)?;
            let mut stream = Vec::new();
            for group in 0..groups {
                for nth in 0..10 {
                    // Every ref names its own object.
                    write!(
                        stream,
                        "tag g{group:03}/t{nth}\nfrom refs/heads/main\ntagger Test <test@example.invalid> 1767300000 +0000\ndata 9\ntag {group:03}/{nth}\n"
                    )?;
                }
            }
            import(root, &stream)?;
            if storage == "packed" {
                git(root, &["pack-refs", "--all"])?;
            }
            let repo = Repository::discover(root)?;
            reset_hotpath_counters();
            let listed = repo.ref_rows(&query(&format, &[b"refs/tags/g005/".to_vec()]))?;
            let work = hotpath_counters();
            assert_eq!(listed.len(), 10, "{storage} {groups}");
            reads.push(work.object_reads + work.header_lookups);
        }
        assert!(
            reads[0] <= 40 && reads.iter().all(|&n| n == reads[0]),
            "{storage}: {reads:?}"
        );
    }
    Ok(())
}

/// Histogram first anchors the blank line, then a slide exposes the long
/// run of x's. Patience has no unique match and falls back to Myers.
#[test]
fn repeated_diff_alignment_work_stays_bounded() -> Result {
    use rgit_core::diff_options::alignment_work;

    let dir = init()?;
    let root = dir.path();
    let file = root.join("repeat");
    for algorithm in ["histogram", "patience"] {
        git(root, &["config", "diff.algorithm", algorithm])?;
        let mut work = Vec::new();
        for lines in [512, 1024, 2048] {
            let repeated = "  x\n".repeat(lines);
            fs::write(&file, format!("{repeated}old\n\n"))?;
            git(root, &["add", "repeat"])?;
            fs::write(&file, format!("insert\n\n{repeated}new\n\n"))?;
            let repo = Repository::discover(root)?;
            let before = alignment_work();
            let patch = repo.diff_patch(false)?;
            let steps = alignment_work() - before;
            assert_eq!(patch, git(root, &["diff", "--full-index"])?.stdout);
            assert!(
                (4 * lines..=16 * lines).contains(&steps),
                "{algorithm} {lines}: {steps}"
            );
            work.push(steps);
        }
        assert!(
            work[1] <= 3 * work[0] && work[2] <= 5 * work[0],
            "{algorithm}: {work:?}"
        );
    }
    Ok(())
}

/// Each anchor first appears at the end of a copy of all anchors so far.
/// Each inserted copy slides up into the preceding insertion opposite the
/// same long deletion. Doubling the number of merges as the deletion grows
/// fourfold must not multiply the work by eight.
#[test]
fn histogram_diff_merges_search_the_final_gap_once() -> Result {
    use rgit_core::diff_options::alignment_work;

    let dir = init()?;
    let root = dir.path();
    git(root, &["config", "diff.algorithm", "histogram"])?;
    let file = root.join("repeat");
    let mut work = Vec::new();
    for (lines, anchors) in [(2048, 8), (4096, 11), (8192, 16)] {
        let mut old = Vec::new();
        for i in 0..lines {
            writeln!(old, "v{i}")?;
        }
        let mut new = b"u\n".to_vec();
        for i in 0..anchors {
            writeln!(old, "a{i}\nfiller")?;
            for j in 0..=i {
                writeln!(new, "a{j}")?;
            }
        }
        new.extend_from_slice(b"new\n");
        fs::write(&file, old)?;
        git(root, &["add", "repeat"])?;
        fs::write(&file, new)?;
        let repo = Repository::discover(root)?;
        let before = alignment_work();
        let patch = repo.diff_patch(false)?;
        work.push(alignment_work() - before);
        assert_eq!(patch, git(root, &["diff", "--full-index"])?.stdout);
    }
    assert!(
        (3 * 2048..=8 * 2048).contains(&work[0])
            && work[1] <= 3 * work[0]
            && work[2] <= 5 * work[0],
        "{work:?}"
    );
    Ok(())
}
