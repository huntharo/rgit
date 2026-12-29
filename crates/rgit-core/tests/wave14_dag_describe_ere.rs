//! Work budgets for narrow tag searches, shared release histories and tree walks.
use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, GraphLimits, Repository,
    describe::DescribeOptions,
    last_modified::LastModifiedOptions,
    store::{hotpath_counters, reset_hotpath_counters},
};
use std::{io::Write, process::Stdio};

#[test]
fn release_tags_skip_side_history_and_bound_failed_descriptions() -> Result {
    for n in [16, 32, 64] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "--bare", "-qb", "main"])?;
        let mut child = git_command(root)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .spawn()?;
        let mut stream = child.stdin.take().ok_or("stdin")?;
        // Each release merges an independent side tip. The side history
        // lies above the oldest release and would survive a fixed cutoff.
        for i in 1..=8 * n {
            writeln!(
                stream,
                "commit refs/heads/side\nmark :{i}\ncommitter A <a@a> {} +0000\ndata 1\nx\n",
                1700000000 + i
            )?;
        }
        writeln!(
            stream,
            "tag side\nfrom :{}\ntagger A <a@a> 1700001000 +0000\ndata 1\nx",
            8 * n
        )?;
        // A single early off-chain release makes newest-side-first
        // traversal scan the entire younger side history.
        writeln!(
            stream,
            "tag early\nfrom :8\ntagger A <a@a> 1700001000 +0000\ndata 1\nx"
        )?;
        for i in 1..=n {
            let mark = 8 * n + i;
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{mark}\ncommitter A <a@a> {} +0000\ndata 1\ny",
                1700000000 + 8 * i
            )?;
            if i > 1 {
                writeln!(stream, "merge :{}", 8 * i - 1)?;
            }
            writeln!(
                stream,
                "\ntag v{i}\nfrom :{mark}\ntagger A <a@a> 1700001000 +0000\ndata 1\nx"
            )?;
        }
        writeln!(
            stream,
            "commit refs/heads/main\ncommitter A <a@a> {} +0000\ndata 1\nz\n",
            1700000001 + 8 * n
        )?;
        drop(stream);
        assert!(child.wait()?.success());
        git(root, &["pack-refs", "--all"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;
        let repo = Repository::discover_history(root)?;
        let mut names: Vec<_> = (1..=n).map(|i| format!("refs/tags/v{i}")).collect();
        names.push("refs/tags/early".to_owned());
        let mut args = vec!["merge-base", "--independent"];
        args.extend(names.iter().map(String::as_str));
        let expected = git(root, &args)?;
        let roots: Vec<_> = names.iter().map(BStr::new).collect();
        reset_hotpath_counters();
        let ids = repo.independent_commits(&roots, GraphLimits::default())?;
        let work = hotpath_counters();
        assert_eq!(ids.len(), 1);
        assert_eq!(format!("{}\n", ids[0]).as_bytes(), expected.stdout);
        assert!(
            (1..=n + 8).contains(&work.graph_visited_nodes),
            "{n} {work:?}"
        );
        assert!(
            work.odb_commit_reads <= n + 1 && work.pack_record_reads <= 3 * n,
            "{n} {work:?}"
        );
        if n >= 32 {
            assert!(work.packed_refs_reads <= 16, "{n} {work:?}");
        }
        for pattern in [
            format!("v{n}"),
            "side".to_owned(),
            "early".to_owned(),
            "v1*".to_owned(),
        ] {
            let expected = git(root, &["describe", "--always", "--match", &pattern, "HEAD"])?;
            reset_hotpath_counters();
            let mut actual = repo.describe(
                None,
                &DescribeOptions {
                    patterns: &[BStr::new(&pattern)],
                    always: true,
                    ..Default::default()
                },
            )?;
            let work = hotpath_counters();
            actual.push(b'\n');
            assert_eq!(actual, expected.stdout);
            let (visits, records) = match pattern.as_str() {
                // Count the unpainted side of a merge and bound each
                // commit by a single expansion even with several names.
                "early" => (9 * n + 1, 8),
                "v1*" => (9 * n + 1, 40),
                _ => (3, 8),
            };
            assert!(
                (1..=visits).contains(&work.graph_visited_nodes),
                "{pattern} {n} {work:?}"
            );
            assert!(
                work.odb_commit_reads <= records && work.pack_record_reads <= records,
                "{n} {work:?}"
            );
            if pattern == "side" {
                assert!(work.graph_pruned_edges > 0, "{work:?}");
            }
        }
    }
    Ok(())
}

#[test]
fn directory_width_never_multiplies_tree_or_blob_reads() -> Result {
    for n in [32, 64, 128] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main"])?;
        std::fs::create_dir_all(root.join("doc/langref"))?;
        for i in 0..n {
            std::fs::write(root.join(format!("doc/langref/item{i}")), format!("{i:04}"))?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "docs"])?;
        std::fs::write(root.join("elsewhere"), b"unrelated")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "other"])?;
        git(root, &["repack", "-adq"])?;
        git(root, &["prune-packed"])?;
        let repo = Repository::discover(root)?;
        reset_hotpath_counters();
        let entries = repo.last_modified(&LastModifiedOptions {
            paths: vec![b"doc/langref/".to_vec()],
            show_trees: true,
            max_depth: Some(0),
            ..Default::default()
        })?;
        let work = hotpath_counters();
        assert_eq!(entries.len(), n + 2);
        assert!((1..=12).contains(&work.pack_record_reads), "{n} {work:?}");
        assert_eq!(work.odb_blob_reads, 0);
        let expected = git_command(root)
            .args([
                "last-modified",
                "-zt",
                "--max-depth=0",
                "HEAD",
                "--",
                "doc/langref/",
            ])
            .output()?;
        if expected.status.success() {
            let mut actual = Vec::new();
            for entry in entries {
                write!(actual, "{}\t", entry.commit)?;
                actual.extend(entry.path);
                actual.push(0);
            }
            assert_eq!(actual, expected.stdout);
        }
        reset_hotpath_counters();
        let stats = repo.repository_structure()?;
        let work = hotpath_counters();
        assert_eq!(stats.counts, [2, 4, (n + 1) as u64, 0]);
        assert_eq!(work.odb_blob_reads, 0);
        assert_eq!(work.header_lookups, n + 7);
        assert!(work.pack_record_reads <= 12, "{work:?}");
    }
    Ok(())
}

#[test]
fn unchanged_prefix_uses_changed_path_graph() -> Result {
    for n in [32, 64, 128] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "--bare", "-qb", "main"])?;
        let mut child = git_command(root)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .spawn()?;
        let mut stream = child.stdin.take().ok_or("stdin")?;
        for i in 0..=n {
            writeln!(
                stream,
                "commit refs/heads/main\ncommitter A <a@a> {} +0000\ndata 1\nx",
                1700000000 + i
            )?;
            if i == 0 {
                writeln!(stream, "M 100644 inline docs/langref/one\ndata 3\none")?;
            }
            writeln!(stream, "M 100644 inline unrelated\ndata 4\n{i:04}\n")?;
        }
        drop(stream);
        assert!(child.wait()?.success());
        // Measure tree selection, independent of the packer's choice
        // of delta-chain length for the newest root tree.
        git(root, &["repack", "-adqf", "--window=0"])?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;
        let repo = Repository::discover(root)?;
        let options = LastModifiedOptions {
            paths: vec![b"docs/langref/".to_vec()],
            show_trees: true,
            max_depth: Some(0),
            ..Default::default()
        };
        reset_hotpath_counters();
        let entries = repo.last_modified(&options)?;
        let work = hotpath_counters();
        assert_eq!(work.graph_visited_nodes, n);
        assert!((1..=16).contains(&work.pack_record_reads), "{n} {work:?}");
        let expected = git(root, &["rev-list", "--max-parents=0", "HEAD"])?;
        assert_eq!(entries.len(), 3);
        for entry in &entries {
            assert_eq!(format!("{}\n", entry.commit).as_bytes(), expected.stdout);
        }
        git(root, &["config", "core.commitGraph", "false"])?;
        assert_eq!(
            entries,
            Repository::discover(root)?.last_modified(&options)?
        );
    }
    Ok(())
}

#[test]
fn structure_matches_git_empty_tree_accounting() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        git(root, &["commit", "--allow-empty", "-qm", "empty"])?;
        for packed in [false, true] {
            if packed {
                git(root, &["repack", "-adq"])?;
            }
            let stats = Repository::discover_integration(root)?.repository_structure()?;
            assert_eq!(stats.counts[1], 1);
            assert_eq!(stats.disk[1], 0, "{hash} packed={packed}");
        }
    }
    Ok(())
}
