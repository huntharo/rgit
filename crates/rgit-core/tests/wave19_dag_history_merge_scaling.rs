//! Wave 19 deterministic work-count and n -> 2n -> 4n scaling tests for
//! merge-tree, lazy commit-graph open, hex-parent merge-base, first-parent
//! rev-list, and Bloom-filtered path history.
use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, GraphLimits, Repository,
    log_show::HistoryDiff,
    rev_list::RevListOptions,
    store::{hotpath_counters, reset_hotpath_counters},
};
use std::{io::Write, process::Stdio};

#[test]
fn merge_tree_skips_untouched_blob_headers_across_n_2n_4n() -> Result {
    for hash in ["sha1", "sha256"] {
        for n in [64usize, 128, 256] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(
                root,
                &["init", "--bare", "-qb", "main", "--object-format", hash],
            )?;
            let mut child = git_command(root)
                .args(["fast-import", "--quiet"])
                .stdin(Stdio::piped())
                .spawn()?;
            let mut input = child.stdin.take().ok_or("fast-import stdin")?;
            writeln!(
                input,
                "commit refs/heads/main\nmark :1\ncommitter A <a@a> 1700000000 +0000\ndata 4\nbase"
            )?;
            writeln!(input, "M 100644 inline hot/left.txt\ndata 4\nold")?;
            writeln!(input, "M 100644 inline hot/right.txt\ndata 4\nold")?;
            for j in 0..n {
                writeln!(
                    input,
                    "M 100644 inline untouched-{j:04}.txt\ndata 8\n{j:08}"
                )?;
            }
            writeln!(input)?;
            writeln!(
                input,
                "commit refs/heads/left\nmark :2\ncommitter A <a@a> 1700000001 +0000\ndata 4\nleft\nfrom :1\nM 100644 inline hot/left.txt\ndata 5\nleft\n"
            )?;
            writeln!(
                input,
                "commit refs/heads/right\nmark :3\ncommitter A <a@a> 1700000002 +0000\ndata 5\nright\nfrom :1\nM 100644 inline hot/right.txt\ndata 6\nright\n"
            )?;
            drop(input);
            assert!(child.wait()?.success());

            let left_hex = String::from_utf8(git(root, &["rev-parse", "left"])?.stdout)?
                .trim()
                .to_owned();
            let right_hex = String::from_utf8(git(root, &["rev-parse", "right"])?.stdout)?
                .trim()
                .to_owned();
            let oracle = git(root, &["merge-tree", "--write-tree", &left_hex, &right_hex])?;

            let repo = Repository::discover_history(root)?;
            reset_hotpath_counters();
            let merged = repo.merge_tree(
                BStr::new(left_hex.as_bytes()),
                BStr::new(right_hex.as_bytes()),
                None,
            )?;
            let work = hotpath_counters();
            assert!(
                merged.conflicts.is_empty(),
                "{hash} n={n}: {:?}",
                merged.conflicts
            );
            assert_eq!(format!("{}\n", merged.id).as_bytes(), oracle.stdout);
            // Untouched sibling blobs must never trigger O(n) header probes or blob reads.
            assert!(
                work.header_lookups <= 8 && work.odb_blob_reads == 0 && work.odb_tree_reads <= 9,
                "{hash} n={n}: expected O(1) merge-tree work, got {work:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn dag_merge_base_first_parent_and_bloom_log_scale_constant_across_n_2n_4n() -> Result {
    for n in [128usize, 256, 512] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "--bare", "-qb", "main"])?;
        let mut child = git_command(root)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .spawn()?;
        let mut input = child.stdin.take().ok_or("fast-import stdin")?;
        for i in 1..=n {
            let path = if i == 1 || i == n - 12 || i == n - 4 {
                "init/main.c"
            } else {
                "cold/noise.txt"
            };
            writeln!(
                input,
                "commit refs/heads/main\nmark :{i}\ncommitter A <a@a> {} +0000\ndata 1\nx\nM 100644 inline {path}\ndata 6\n{i:06}\n",
                1700000000 + i
            )?;
        }
        let split = n - 6;
        writeln!(
            input,
            "commit refs/heads/side\nmark :{}\ncommitter A <a@a> {} +0000\ndata 1\ns\nfrom :{split}\nM 100644 inline side/only.txt\ndata 1\ns\n",
            n + 1,
            1700000000 + n + 1
        )?;
        writeln!(
            input,
            "commit refs/heads/merge\nmark :{}\ncommitter A <a@a> {} +0000\ndata 1\nm\nfrom :{n}\nmerge :{}\n",
            n + 2,
            1700000000 + n + 2,
            n + 1
        )?;
        drop(input);
        assert!(child.wait()?.success());
        git(root, &["repack", "-adf", "--window=0"])?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;

        let merge_hex = String::from_utf8(git(root, &["rev-parse", "merge"])?.stdout)?
            .trim()
            .to_owned();
        let p1 = format!("{merge_hex}^1");
        let p2 = format!("{merge_hex}^2");

        let repo = Repository::discover_history(root)?;

        // 1. Hex-parent merge-base must stay O(1) in commit reads and graph visits.
        let expected_base = git(root, &["merge-base", &p1, &p2])?.stdout;
        reset_hotpath_counters();
        let base = repo
            .merge_base(
                BStr::new(p1.as_bytes()),
                BStr::new(p2.as_bytes()),
                GraphLimits::default(),
            )?
            .ok_or("missing merge-base")?;
        let work = hotpath_counters();
        assert_eq!(format!("{base}\n").as_bytes(), expected_base);
        assert!(
            work.odb_commit_reads <= 4 && work.graph_visited_nodes <= 32,
            "n={n}: merge-base work grew: {work:?}"
        );

        // 2. rev-list --first-parent main~8..main must stay O(1) across growing history.
        let expected_fp = git(root, &["rev-list", "--first-parent", "main~8..main"])?.stdout;
        reset_hotpath_counters();
        let fp = repo.rev_list(
            &[BStr::new(b"main~8..main")],
            &RevListOptions {
                first_parent: true,
                read_grafts: true,
                ..Default::default()
            },
            GraphLimits::default(),
        )?;
        let work = hotpath_counters();
        let actual_fp: String = fp.commits.iter().map(|c| format!("{}\n", c.id)).collect();
        assert_eq!(actual_fp.as_bytes(), expected_fp);
        assert_eq!(fp.commits.len(), 8);
        assert!(
            work.odb_commit_reads <= 12 && work.graph_visited_nodes <= 16,
            "n={n}: first-parent rev-list work grew: {work:?}"
        );

        // 3. Bloom-filtered path history with small max_count must decode O(1) trees.
        let expected_log = git(
            root,
            &["rev-list", "--max-count=2", "main", "--", "init/main.c"],
        )?
        .stdout;
        reset_hotpath_counters();
        let history = repo.history(
            BStr::new(b"main"),
            2,
            &[b"init/main.c".to_vec()],
            HistoryDiff::None,
            false,
        )?;
        let work = hotpath_counters();
        let actual_log: String = history.iter().map(|e| format!("{}\n", e.id)).collect();
        assert_eq!(actual_log.as_bytes(), expected_log);
        assert!(
            work.odb_tree_reads <= 16,
            "n={n}: bloom path history read too many trees: {work:?}"
        );
    }
    Ok(())
}
