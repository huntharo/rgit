//! Wave 23 Lane 1 deterministic work-count, `n`/`2n`/`4n` scaling, and
//! dual-hash (SHA-1 & SHA-256) Git-parity regression tests:
//! - PWR-1309 (W23-A): parent-rewritten `rev-list --bisect` weights + top-down
//!   TREESAME merge pruning and trailing-slash literal directory `treesame`.
//! - PWR-1310 (W23-B): generation-pruned multi-tip `merge-base --octopus` over
//!   `WalkGraph` reusing one `Paint` slab buffer across folds.
//! - PWR-1313 (W23-E/G): generation-pruned per-tip `WalkGraph` `describe --contains`
//!   (`revision_names_for`) + `describe --debug`.
//! - PWR-1317 (W23-L): zero-inflation streaming graph-only `log --format`
//!   (`try_stream_graph_log`) + lightweight author-header scanning for
//!   `rev-list --author-date-order --boundary`.

use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, GraphLimits, Repository,
    describe::DescribeOptions,
    name_rev::NameRevOptions,
    rev_list::{BisectMode, Order, RevListOptions},
    store::{hotpath_counters, reset_hotpath_counters},
};
use std::{io::Write, path::Path, process::Stdio};

fn run_fast_import(root: &Path, stream: &[u8]) -> Result {
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("stdin")?.write_all(stream)?;
    let status = child.wait()?;
    assert!(status.success(), "fast-import failed: {status}");
    Ok(())
}

fn git_stdout(root: &Path, args: &[&str]) -> Result<String> {
    let out = git_command(root).args(args).output()?;
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?)
}

#[test]
fn wave23_bisect_path_rewritten_midpoint_and_all_dual_hash_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;

        // Build a DAG with:
        // - root commit (mark :1)
        // - mainline alternating non-mm commits and mm/ commits
        // - a side branch touching ONLY non-mm/ (should be pruned top-down!)
        // - a side branch touching mm/ merged back into mainline with conflict resolution
        let mut stream = Vec::new();
        let mut mark = 1usize;
        let mut ts = 1_700_000_000usize;
        let mut next_ts = || {
            ts += 60;
            ts
        };

        writeln!(
            stream,
            "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {} +0000\ndata 4\nroot\nM 100644 inline mm/a.c\ndata 2\n0\nM 100644 inline other/x.c\ndata 2\n0\n",
            next_ts()
        )?;
        let base_mark = mark;
        writeln!(stream, "reset refs/tags/v0\nfrom :{base_mark}")?;

        for round in 1..=8usize {
            for k in 1..=4usize {
                mark += 1;
                let msg = format!("other {round}-{k}\n");
                let body = format!("o-{round}-{k}\n");
                writeln!(
                    stream,
                    "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {} +0000\ndata {}\n{msg}M 100644 inline other/x.c\ndata {}\n{body}",
                    next_ts(),
                    msg.len(),
                    body.len()
                )?;
            }
            mark += 1;
            let msg = format!("mm {round}\n");
            let body = format!("mm-{round}\n");
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {} +0000\ndata {}\n{msg}M 100644 inline mm/a.c\ndata {}\n{body}",
                next_ts(),
                msg.len(),
                body.len()
            )?;
        }
        let main_mid = mark;

        // Non-mm side branch (20 commits touching only drivers/net.c)
        let mut prev = base_mark;
        for k in 1..=20usize {
            mark += 1;
            let msg = format!("drv {k}\n");
            let body = format!("d-{k}\n");
            writeln!(
                stream,
                "commit refs/heads/drv\nmark :{mark}\ncommitter A <a@b.test> {} +0000\ndata {}\n{msg}from :{prev}\nM 100644 inline drivers/net.c\ndata {}\n{body}",
                next_ts(),
                msg.len(),
                body.len()
            )?;
            prev = mark;
        }
        let drv_tip = prev;

        // Merge drv into main (TREESAME on mm/ to main_mid!)
        mark += 1;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {} +0000\ndata 9\nmerge drv\nfrom :{main_mid}\nmerge :{drv_tip}\nM 100644 inline drivers/net.c\ndata 5\nd-20\n",
            next_ts()
        )?;
        let after_drv = mark;

        // mm side branch (4 mm/ commits interleaved with non-mm commits)
        let mut side_prev = base_mark;
        for k in 1..=4usize {
            mark += 1;
            let msg = format!("side-other {k}\n");
            let body = format!("so-{k}\n");
            writeln!(
                stream,
                "commit refs/heads/mm-side\nmark :{mark}\ncommitter A <a@b.test> {} +0000\ndata {}\n{msg}from :{side_prev}\nM 100644 inline other/side.c\ndata {}\n{body}",
                next_ts(),
                msg.len(),
                body.len()
            )?;
            side_prev = mark;

            mark += 1;
            let msg = format!("side-mm {k}\n");
            let body = format!("sm-{k}\n");
            writeln!(
                stream,
                "commit refs/heads/mm-side\nmark :{mark}\ncommitter A <a@b.test> {} +0000\ndata {}\n{msg}from :{side_prev}\nM 100644 inline mm/side.c\ndata {}\n{body}",
                next_ts(),
                msg.len(),
                body.len()
            )?;
            side_prev = mark;
        }
        let mm_side_tip = side_prev;

        // Merge mm-side into main (changes mm/ relative to both parents!)
        mark += 1;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {} +0000\ndata 13\nmerge mm-side\nfrom :{after_drv}\nmerge :{mm_side_tip}\nM 100644 inline mm/side.c\ndata 5\nsm-4\n",
            next_ts()
        )?;
        for k in 1..=3usize {
            mark += 1;
            let msg = format!("tail-other {k}\n");
            let body = format!("to-{k}\n");
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {} +0000\ndata {}\n{msg}M 100644 inline other/x.c\ndata {}\n{body}",
                next_ts(),
                msg.len(),
                body.len()
            )?;
        }
        writeln!(stream, "reset refs/tags/v1\nfrom :{mark}")?;

        run_fast_import(root, &stream)?;
        git(root, &["repack", "-adf", "--window=0"])?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;

        let repo = Repository::discover_history(root)?;

        // Compare --bisect midpoint with `git rev-list --bisect v0..v1 -- mm/`
        let expected_mid = git_stdout(root, &["rev-list", "--bisect", "v0..v1", "--", "mm/"])?;
        let opts = RevListOptions {
            bisect: Some(BisectMode::Midpoint),
            paths: vec![b"mm/".to_vec()],
            ..Default::default()
        };
        let got = repo.rev_list(&[BStr::new(b"v0..v1")], &opts, GraphLimits::default())?;
        assert_eq!(got.commits.len(), 1, "{hash}: expected 1 midpoint commit");
        assert_eq!(
            format!("{}\n", got.commits[0].id),
            expected_mid,
            "{hash}: bisect midpoint mismatch on path-filtered merge DAG"
        );
        let bisect = got.bisect.as_ref().ok_or("missing bisect result")?;
        assert!(
            bisect.distances[&got.commits[0].id] >= 5,
            "{hash}: expected true midpoint distance >= 5, got {}",
            bisect.distances[&got.commits[0].id]
        );

        // Compare --bisect-all exact ordering and per-commit distances
        let expected_all = git_stdout(root, &["rev-list", "--bisect-all", "v0..v1", "--", "mm/"])?;
        let all_opts = RevListOptions {
            bisect: Some(BisectMode::All),
            paths: vec![b"mm/".to_vec()],
            ..Default::default()
        };
        let got_all = repo.rev_list(&[BStr::new(b"v0..v1")], &all_opts, GraphLimits::default())?;
        let all_bisect = got_all.bisect.as_ref().ok_or("missing bisect-all result")?;
        let expected_pairs: Vec<(&str, usize)> = expected_all
            .lines()
            .map(|line| -> Result<(&str, usize)> {
                let id = line
                    .split_whitespace()
                    .next()
                    .ok_or("missing bisect-all oid")?;
                let dist = line
                    .split("dist=")
                    .nth(1)
                    .ok_or("missing dist=")?
                    .trim_end_matches(')')
                    .parse::<usize>()?;
                Ok((id, dist))
            })
            .collect::<Result<Vec<_>>>()?;
        let got_pairs: Vec<(String, usize)> = got_all
            .commits
            .iter()
            .map(|c| (c.id.to_string(), all_bisect.distances[&c.id]))
            .collect();
        assert_eq!(got_pairs.len(), expected_pairs.len(), "{hash}: count");
        for ((gid, gd), (eid, ed)) in got_pairs.iter().zip(&expected_pairs) {
            assert_eq!(
                (gid.as_str(), *gd),
                (*eid, *ed),
                "{hash}: bisect-all row mismatch"
            );
        }
    }
    Ok(())
}

#[test]
fn wave23_bisect_path_topdown_merge_pruning_n_2n_4n_scaling() -> Result {
    let mut tree_reads = Vec::new();
    let mut commit_reads = Vec::new();
    for &side_commits in &[120usize, 240, 480] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main"])?;

        let mut stream = Vec::new();
        let mut mark = 1usize;
        let mut ts = 1_700_000_000usize;
        let mut next_ts = || {
            ts += 10;
            ts
        };
        writeln!(
            stream,
            "commit refs/heads/main\nmark :1\ncommitter A <a@b.test> {} +0000\ndata 4\nroot\nM 100644 inline mm/core.c\ndata 2\n0\nM 100644 inline drivers/x.c\ndata 2\n0\n",
            next_ts()
        )?;
        writeln!(stream, "reset refs/tags/v0\nfrom :1")?;

        // Build `side_commits` non-mm commits on a branch merged into main,
        // plus 10 mm/ commits on mainline. Top-down TREESAME merge pruning
        // must never descend into the non-mm side branch!
        let mut side_prev = 1usize;
        for k in 1..=side_commits {
            mark += 1;
            let msg = format!("drv {k}\n");
            let body = format!("d-{k}\n");
            writeln!(
                stream,
                "commit refs/heads/drv\nmark :{mark}\ncommitter A <a@b.test> {} +0000\ndata {}\n{msg}from :{side_prev}\nM 100644 inline drivers/x.c\ndata {}\n{body}",
                next_ts(),
                msg.len(),
                body.len()
            )?;
            side_prev = mark;
        }
        let drv_tip = side_prev;

        let mut main_prev = 1usize;
        for k in 1..=10usize {
            mark += 1;
            let msg = format!("mm {k}\n");
            let body = format!("m-{k}\n");
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {} +0000\ndata {}\n{msg}from :{main_prev}\nM 100644 inline mm/core.c\ndata {}\n{body}",
                next_ts(),
                msg.len(),
                body.len()
            )?;
            main_prev = mark;
        }
        // Merge the huge non-mm branch into main (TREESAME on mm/ to main_prev!)
        mark += 1;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {} +0000\ndata 9\nmerge drv\nfrom :{main_prev}\nmerge :{drv_tip}\nM 100644 inline drivers/x.c\ndata {}\nd-{side_commits}\n",
            next_ts(),
            side_commits.to_string().len() + 3
        )?;
        writeln!(stream, "reset refs/tags/v1\nfrom :{mark}")?;

        run_fast_import(root, &stream)?;
        git(root, &["repack", "-adf", "--window=0"])?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;

        let repo = Repository::discover_history(root)?;
        reset_hotpath_counters();
        let opts = RevListOptions {
            bisect: Some(BisectMode::Midpoint),
            paths: vec![b"mm/".to_vec()],
            ..Default::default()
        };
        let got = repo.rev_list(&[BStr::new(b"v0..v1")], &opts, GraphLimits::default())?;
        let counters = hotpath_counters();
        assert_eq!(got.commits.len(), 1);
        let expected = git_stdout(root, &["rev-list", "--bisect", "v0..v1", "--", "mm/"])?;
        assert_eq!(format!("{}\n", got.commits[0].id), expected);

        tree_reads.push(counters.odb_tree_reads);
        commit_reads.push(counters.odb_commit_reads);
    }
    // Scaling invariant: non-mm side branch of size 120/240/480 is completely
    // pruned top-down, so tree reads and commit reads stay O(1) across 4x growth!
    assert_eq!(
        tree_reads[0], tree_reads[2],
        "expected constant tree reads across 120/240/480 pruned side branch: {tree_reads:?}"
    );
    assert!(
        commit_reads[2] <= 4,
        "expected <= 4 commit reads (ADR-0002 entries only), got {commit_reads:?}"
    );
    Ok(())
}

#[test]
fn wave23_octopus_merge_base_dual_hash_and_n_2n_4n_scaling() -> Result {
    // 1. Dual-hash parity on 5-parent octopus merge + duplicates + criss-cross + disjoint
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;

        let mut stream = Vec::new();
        let mut ts = 1_700_000_000usize;
        let mut next_ts = || {
            ts += 30;
            ts
        };
        // 30 base trunk commits
        for i in 1..=30usize {
            let msg = format!("base {i}\n");
            let body = format!("b{i}\n");
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{i}\ncommitter A <a@b.test> {} +0000\ndata {}\n{msg}M 100644 inline base.txt\ndata {}\n{body}",
                next_ts(),
                msg.len(),
                body.len()
            )?;
        }
        let mut mark = 30usize;
        // 5 branches forking from commits 20, 22, 24, 26, 28
        let mut tips = Vec::new();
        for (b, fork) in [20usize, 22, 24, 26, 28].into_iter().enumerate() {
            let mut prev = fork;
            for step in 1..=5usize {
                mark += 1;
                let msg = format!("br{b}-{step}\n");
                let body = format!("v{b}-{step}\n");
                writeln!(
                    stream,
                    "commit refs/heads/br{b}\nmark :{mark}\ncommitter A <a@b.test> {} +0000\ndata {}\n{msg}from :{prev}\nM 100644 inline f{b}.txt\ndata {}\n{body}",
                    next_ts(),
                    msg.len(),
                    body.len()
                )?;
                prev = mark;
            }
            tips.push(prev);
        }
        // 5-parent octopus merge
        mark += 1;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {} +0000\ndata 8\noctopus\nfrom :{}\nmerge :{}\nmerge :{}\nmerge :{}\nmerge :{}",
            next_ts(),
            tips[0],
            tips[1],
            tips[2],
            tips[3],
            tips[4]
        )?;
        // Also an unrelated orphan root for disjoint octopus test
        mark += 1;
        writeln!(
            stream,
            "commit refs/heads/orphan\nmark :{mark}\ncommitter A <a@b.test> {} +0000\ndata 7\norphan\nM 100644 inline o.txt\ndata 2\no\n",
            next_ts()
        )?;

        run_fast_import(root, &stream)?;
        git(root, &["repack", "-adf", "--window=0"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;

        let octo_hex = git_stdout(root, &["rev-parse", "main"])?.trim().to_owned();
        let parent_specs: Vec<String> = (1..=5).map(|i| format!("{octo_hex}^{i}")).collect();
        let parent_refs: Vec<&str> = parent_specs.iter().map(String::as_str).collect();
        let mut git_args = vec!["merge-base", "--octopus"];
        git_args.extend_from_slice(&parent_refs);
        let expected = git_stdout(root, &git_args)?;

        let repo = Repository::discover_history(root)?;
        let bstr_specs: Vec<&BStr> = parent_specs
            .iter()
            .map(|s| BStr::new(s.as_bytes()))
            .collect();
        let got = repo.octopus_merge_bases(&bstr_specs, GraphLimits::default())?;
        assert_eq!(got.len(), 1, "{hash}: expected single octopus base");
        assert_eq!(format!("{}\n", got[0]), expected, "{hash}: octopus base");

        // Disjoint octopus must return empty
        let disjoint = repo.octopus_merge_bases(
            &[BStr::new(b"br0"), BStr::new(b"br1"), BStr::new(b"orphan")],
            GraphLimits::default(),
        )?;
        assert!(
            disjoint.is_empty(),
            "{hash}: disjoint octopus must be empty"
        );
    }

    // 2. n / 2n / 4n scaling: growing ancient trunk below 5-parent octopus
    //    must keep graph_visited_nodes and odb_commit_reads strictly O(1)!
    let mut visited = Vec::new();
    let mut commit_reads = Vec::new();
    for &trunk in &[200usize, 400, 800] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main"])?;

        let mut stream = Vec::new();
        let mut ts = 1_700_000_000usize;
        let mut next_ts = || {
            ts += 10;
            ts
        };
        for i in 1..=trunk {
            let msg = format!("t{i}\n");
            let body = format!("{i}\n");
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{i}\ncommitter A <a@b.test> {} +0000\ndata {}\n{msg}M 100644 inline t.txt\ndata {}\n{body}",
                next_ts(),
                msg.len(),
                body.len()
            )?;
        }
        let mut mark = trunk;
        let mut tips = Vec::new();
        for b in 0..5usize {
            let mut prev = trunk - 5 + b;
            for step in 1..=8usize {
                mark += 1;
                let msg = format!("b{b}-{step}\n");
                let body = format!("{b}-{step}\n");
                writeln!(
                    stream,
                    "commit refs/heads/b{b}\nmark :{mark}\ncommitter A <a@b.test> {} +0000\ndata {}\n{msg}from :{prev}\nM 100644 inline f{b}.txt\ndata {}\n{body}",
                    next_ts(),
                    msg.len(),
                    body.len()
                )?;
                prev = mark;
            }
            tips.push(prev);
        }
        mark += 1;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {} +0000\ndata 5\nocto\nfrom :{}\nmerge :{}\nmerge :{}\nmerge :{}\nmerge :{}",
            next_ts(),
            tips[0],
            tips[1],
            tips[2],
            tips[3],
            tips[4]
        )?;
        run_fast_import(root, &stream)?;
        git(root, &["repack", "-adf", "--window=0"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;

        let octo = git_stdout(root, &["rev-parse", "main"])?.trim().to_owned();
        let specs: Vec<String> = (1..=5).map(|i| format!("{octo}^{i}")).collect();
        let bstrs: Vec<&BStr> = specs.iter().map(|s| BStr::new(s.as_bytes())).collect();
        let repo = Repository::discover_history(root)?;

        reset_hotpath_counters();
        let got = repo.octopus_merge_bases(&bstrs, GraphLimits::default())?;
        let counters = hotpath_counters();
        assert_eq!(got.len(), 1);
        visited.push(counters.graph_visited_nodes);
        commit_reads.push(counters.odb_commit_reads);
    }
    assert_eq!(
        visited[0], visited[2],
        "expected O(1) visited nodes across 200/400/800 ancient trunk: {visited:?}"
    );
    assert!(
        commit_reads[2] <= 8,
        "expected O(1) commit reads (entry + answer ADR-0002 checks only), got {commit_reads:?}"
    );
    Ok(())
}

#[test]
fn wave23_describe_contains_and_debug_dual_hash_and_scaling() -> Result {
    // 1. Dual-hash parity for `describe --contains` (including MERGE_COST & tags) and `--debug`
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;

        let mut stream = Vec::new();
        let mut ts = 1_700_000_000usize;
        let mut next_ts = || {
            ts += 60;
            ts
        };
        // 1..=20 linear base + annotated tag v1.0 at 5
        for i in 1..=20usize {
            let msg = format!("c{i}\n");
            let body = format!("{i}\n");
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{i}\ncommitter A <a@b.test> {} +0000\ndata {}\n{msg}M 100644 inline a.txt\ndata {}\n{body}",
                next_ts(),
                msg.len(),
                body.len()
            )?;
            if i == 5 {
                writeln!(
                    stream,
                    "tag v1.0\nfrom :5\ntagger A <a@b.test> {} +0000\ndata 4\nv1.0",
                    next_ts()
                )?;
            }
        }
        // Side branch from 10 with 3 commits (21, 22, 23), merged at 24
        let mut prev = 10usize;
        for j in 21..=23usize {
            let msg = format!("side {j}\n");
            let body = format!("s{j}\n");
            writeln!(
                stream,
                "commit refs/heads/side\nmark :{j}\ncommitter A <a@b.test> {} +0000\ndata {}\n{msg}from :{prev}\nM 100644 inline s.txt\ndata {}\n{body}",
                next_ts(),
                msg.len(),
                body.len()
            )?;
            prev = j;
        }
        writeln!(
            stream,
            "commit refs/heads/main\nmark :24\ncommitter A <a@b.test> {} +0000\ndata 6\nmerge\nfrom :20\nmerge :23\nM 100644 inline s.txt\ndata 4\ns23\n",
            next_ts()
        )?;
        writeln!(
            stream,
            "tag v2.0\nfrom :24\ntagger A <a@b.test> {} +0000\ndata 4\nv2.0",
            next_ts()
        )?;
        // Additional newer commits 25..=28 + tag v2.1
        for i in 25..=28usize {
            let msg = format!("c{i}\n");
            let body = format!("{i}\n");
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{i}\ncommitter A <a@b.test> {} +0000\ndata {}\n{msg}M 100644 inline a.txt\ndata {}\n{body}",
                next_ts(),
                msg.len(),
                body.len()
            )?;
        }
        writeln!(
            stream,
            "tag v2.1\nfrom :28\ntagger A <a@b.test> {} +0000\ndata 4\nv2.1",
            next_ts()
        )?;

        run_fast_import(root, &stream)?;
        git(root, &["pack-refs", "--all"])?;
        git(root, &["repack", "-adf", "--window=0"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;

        let repo = Repository::discover_history(root)?;
        for rev in ["v2.0^2", "v2.0^2~1", "v2.0^2~2", "v2.0~3", "v2.0", "v1.0"] {
            let expected = git_stdout(root, &["describe", "--contains", rev])?;
            let target = repo.resolve(BStr::new(format!("{rev}^{{commit}}").as_bytes()))?;
            let names = repo.revision_names_for(
                &NameRevOptions {
                    tags: true,
                    name_only: true,
                    patterns: &[],
                    exclude: &[],
                },
                &[target],
            )?;
            let got = String::from_utf8(names.name(target).ok_or("missing contains name")?)?;
            assert_eq!(format!("{got}\n"), expected, "{hash}: contains {rev}");
        }

        // Verify describe_with_debug matches describe stdout and emits expected debug lines
        let expected_desc = git_stdout(root, &["describe", "main~2"])?;
        let (out, dbg) =
            repo.describe_with_debug(Some(BStr::new(b"main~2")), &DescribeOptions::default())?;
        assert_eq!(format!("{}\n", String::from_utf8(out)?), expected_desc);
        let dbg_str = String::from_utf8(dbg)?;
        assert!(dbg_str.contains("describe main~2\n"), "{dbg_str}");
        assert!(
            dbg_str.contains("No exact match on refs or tags, searching to describe\n"),
            "{dbg_str}"
        );
        assert!(dbg_str.contains("annotated"), "{dbg_str}");
        assert!(dbg_str.contains("traversed "), "{dbg_str}");
    }

    // 2. n / 2n / 4n scaling: growing ancient history + old tags below target
    //    must keep `odb_commit_reads` and `graph_visited_nodes` strictly O(1)!
    let mut visited = Vec::new();
    let mut commit_reads = Vec::new();
    let mut pruned = Vec::new();
    for &old_tags in &[100usize, 200, 400] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main"])?;

        let mut stream = Vec::new();
        let mut ts = 1_700_000_000usize;
        let mut next_ts = || {
            ts += 10;
            ts
        };
        for i in 1..=old_tags {
            let msg = format!("old {i}\n");
            let body = format!("{i}\n");
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{i}\ncommitter A <a@b.test> {} +0000\ndata {}\n{msg}M 100644 inline f.txt\ndata {}\n{body}",
                next_ts(),
                msg.len(),
                body.len()
            )?;
            writeln!(
                stream,
                "tag old-{i:04}\nfrom :{i}\ntagger A <a@b.test> {} +0000\ndata 3\nold",
                next_ts()
            )?;
        }
        // Target commit right above all `old_tags`
        let target_mark = old_tags + 1;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{target_mark}\ncommitter A <a@b.test> {} +0000\ndata 6\ntarget\nM 100644 inline f.txt\ndata 7\ntarget\n",
            next_ts()
        )?;
        // 15 commits above target + 3 newer tags
        for j in 1..=15usize {
            let m = target_mark + j;
            let msg = format!("new {j}\n");
            let body = format!("n{j}\n");
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{m}\ncommitter A <a@b.test> {} +0000\ndata {}\n{msg}M 100644 inline f.txt\ndata {}\n{body}",
                next_ts(),
                msg.len(),
                body.len()
            )?;
            if j % 5 == 0 {
                writeln!(
                    stream,
                    "tag new-{j:02}\nfrom :{m}\ntagger A <a@b.test> {} +0000\ndata 3\nnew",
                    next_ts()
                )?;
            }
        }
        run_fast_import(root, &stream)?;
        git(root, &["pack-refs", "--all"])?;
        git(root, &["repack", "-adf", "--window=0"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;

        let target_hex = git_stdout(root, &["rev-parse", "HEAD~15"])?
            .trim()
            .to_owned();
        let expected = git_stdout(root, &["describe", "--contains", &target_hex])?;
        let repo = Repository::discover_history(root)?;
        let target = repo.resolve(BStr::new(target_hex.as_bytes()))?;

        reset_hotpath_counters();
        let names = repo.revision_names_for(
            &NameRevOptions {
                tags: true,
                name_only: true,
                patterns: &[],
                exclude: &[],
            },
            &[target],
        )?;
        let counters = hotpath_counters();
        let got = String::from_utf8(names.name(target).ok_or("missing name")?)?;
        assert_eq!(format!("{got}\n"), expected);

        visited.push(counters.graph_visited_nodes);
        commit_reads.push(counters.odb_commit_reads);
        pruned.push(counters.graph_pruned_edges);
    }
    assert_eq!(
        visited[0], visited[2],
        "expected O(1) visited nodes across 100/200/400 older tags: {visited:?}"
    );
    assert!(
        commit_reads[2] <= 4,
        "expected O(1) commit reads (target + winning tag ADR-0002 checks only), got {commit_reads:?}"
    );
    assert!(
        pruned[2] > pruned[0] * 3,
        "expected generation pruning to discard all ancient tags: {pruned:?}"
    );
    Ok(())
}

#[test]
fn wave23_stream_graph_log_and_author_date_order_boundary_scaling_and_parity() -> Result {
    // 1. n / 2n / 4n scaling: streaming graph-only log with --boundary must
    //    inflate ZERO non-entry commit objects regardless of DAG size!
    let mut commit_reads = Vec::new();
    for &n in &[100usize, 200, 400] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main"])?;

        let mut stream = Vec::new();
        let mut ts = 1_700_000_000usize;
        let mut next_ts = || {
            ts += 10;
            ts
        };
        // Build a base chain of `n` commits, then a mainline merging every 3rd
        // base commit so `base..main --boundary` produces O(n) boundary commits.
        for i in 1..=n {
            let msg = format!("base {i}\n");
            let body = format!("b{i}\n");
            writeln!(
                stream,
                "commit refs/heads/base\nmark :{i}\ncommitter A <a@b.test> {} +0000\ndata {}\n{msg}M 100644 inline b.txt\ndata {}\n{body}",
                next_ts(),
                msg.len(),
                body.len()
            )?;
        }
        let mut mark = n;
        let mut prev = 1usize;
        for i in 1..=n {
            mark += 1;
            let msg = format!("top {i}\n");
            let body = format!("t{i}\n");
            if i % 3 == 0 {
                writeln!(
                    stream,
                    "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {} +0000\ndata {}\n{msg}from :{prev}\nmerge :{i}\nM 100644 inline t.txt\ndata {}\n{body}",
                    next_ts(),
                    msg.len(),
                    body.len()
                )?;
            } else {
                writeln!(
                    stream,
                    "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {} +0000\ndata {}\n{msg}from :{prev}\nM 100644 inline t.txt\ndata {}\n{body}",
                    next_ts(),
                    msg.len(),
                    body.len()
                )?;
            }
            prev = mark;
        }
        run_fast_import(root, &stream)?;
        git(root, &["repack", "-adf", "--window=0"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;

        let repo = Repository::discover_history(root)?;
        let walk = RevListOptions {
            boundary: true,
            order: Order::Topo,
            ..Default::default()
        };
        let mut rows = Vec::new();
        reset_hotpath_counters();
        let streamed = repo.try_stream_graph_log(
            &[BStr::new(b"base..main")],
            &walk,
            true,
            true,
            |row| -> Result<()> {
                let tree = row.tree.ok_or("missing tree")?;
                rows.push(format!(
                    "{} {} {} {}",
                    row.mark.map_or('>', char::from),
                    row.id,
                    tree,
                    row.committer_time
                ));
                Ok(())
            },
        )?;
        let counters = hotpath_counters();
        assert!(streamed, "expected graph-only streaming fast path");
        let expected = git_stdout(
            root,
            &[
                "log",
                "--boundary",
                "--topo-order",
                "--format=%m %H %T %ct",
                "base..main",
            ],
        )?;
        assert_eq!(rows.join("\n") + "\n", expected);
        commit_reads.push(counters.odb_commit_reads);
    }
    assert!(
        commit_reads[2] <= 4,
        "expected O(1) commit reads (entry tips only) across 100/200/400 DAG: {commit_reads:?}"
    );

    // 2. Dual-hash parity for `rev-list --author-date-order --boundary` with skewed author dates
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;

        let mut stream = Vec::new();
        for i in 1..=25usize {
            // Deliberately invert author timestamp vs committer timestamp!
            let author_ts = 1_600_000_000 + (30 - i) * 100;
            let commit_ts = 1_700_000_000 + i * 100;
            let msg = format!("b{i}\n");
            let body = format!("{i}\n");
            writeln!(
                stream,
                "commit refs/heads/base\nmark :{i}\nauthor A <a@b.test> {author_ts} +0000\ncommitter C <c@b.test> {commit_ts} +0000\ndata {}\n{msg}M 100644 inline b.txt\ndata {}\n{body}",
                msg.len(),
                body.len()
            )?;
        }
        let mut mark = 25usize;
        let mut prev = 1usize;
        for i in 1..=25usize {
            mark += 1;
            let author_ts = 1_650_000_000 + ((i * 7) % 25) * 100;
            let commit_ts = 1_710_000_000 + i * 100;
            let msg = format!("m{i}\n");
            let body = format!("m{i}\n");
            let merge_line = if i % 4 == 0 {
                format!("merge :{i}\n")
            } else {
                String::new()
            };
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{mark}\nauthor A <a@b.test> {author_ts} +0000\ncommitter C <c@b.test> {commit_ts} +0000\ndata {}\n{msg}from :{prev}\n{merge_line}M 100644 inline m.txt\ndata {}\n{body}",
                msg.len(),
                body.len()
            )?;
            prev = mark;
        }
        run_fast_import(root, &stream)?;
        git(root, &["repack", "-adf", "--window=0"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;

        let expected = git_stdout(
            root,
            &[
                "rev-list",
                "--author-date-order",
                "--boundary",
                "base..main",
            ],
        )?;
        let repo = Repository::discover_history(root)?;
        let listed = repo.rev_list(
            &[BStr::new(b"base..main")],
            &RevListOptions {
                order: Order::AuthorDate,
                boundary: true,
                ..Default::default()
            },
            GraphLimits::default(),
        )?;
        let mut got = String::new();
        for c in &listed.commits {
            got.push_str(&format!("{}\n", c.id));
        }
        for b in &listed.boundary {
            got.push_str(&format!("-{b}\n"));
        }
        assert_eq!(got, expected, "{hash}: author-date-order --boundary parity");
    }
    Ok(())
}

#[test]
fn wave23_stream_graph_log_rejects_corrupt_parent_oid_and_stale_tip_row() -> Result {
    // Regression for ADR-0002 coverage on `%P` parent OIDs and `use_rev_list`
    // entry verification: corrupting an excluded merge-base OID in OIDL or a
    // tip's tree OID in CDAT must cause `try_stream_graph_log` to decline
    // (`Ok(false)`) before emitting any row so callers fall back to objects.
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;

        let mut stream = Vec::new();
        for i in 1..=6usize {
            let ts = 1_700_000_000 + i * 60;
            let parent = if i == 1 {
                String::new()
            } else {
                format!("from :{}\n", i - 1)
            };
            writeln!(
                stream,
                "commit refs/heads/base\nmark :{i}\nauthor A <a@b.test> {ts} +0000\ncommitter C <c@b.test> {ts} +0000\ndata 2\nb\n{parent}M 100644 inline f.txt\ndata 2\n{i}\n"
            )?;
        }
        writeln!(
            stream,
            "commit refs/heads/main\nmark :7\nauthor A <a@b.test> 1700000500 +0000\ncommitter C <c@b.test> 1700000500 +0000\ndata 2\nm\nfrom :4\nM 100644 inline m.txt\ndata 2\nm\n"
        )?;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :8\nauthor A <a@b.test> 1700000600 +0000\ncommitter C <c@b.test> 1700000600 +0000\ndata 2\nm\nfrom :7\nM 100644 inline m.txt\ndata 3\nm2\n"
        )?;
        run_fast_import(root, &stream)?;
        git(root, &["commit-graph", "write", "--reachable"])?;

        let cg_path = root.join(".git/objects/info/commit-graph");
        let good = std::fs::read(&cg_path)?;
        let width = if hash == "sha1" { 20 } else { 32 };
        // Parse chunk table: 8-byte header + (4-byte id, 8-byte offset) entries.
        let chunk_count = good[6] as usize;
        let mut oidl = 0usize;
        let mut cdat = 0usize;
        for c in 0..chunk_count {
            let off = 8 + c * 12;
            let id = &good[off..off + 4];
            let start = u64::from_be_bytes(good[off + 4..off + 12].try_into()?) as usize;
            if id == b"OIDL" {
                oidl = start;
            } else if id == b"CDAT" {
                cdat = start;
            }
        }
        assert!(oidl > 0 && cdat > 0);

        let all_ids: Vec<String> = {
            let mut v: Vec<String> = git_stdout(root, &["rev-list", "--all"])?
                .lines()
                .map(str::to_owned)
                .collect();
            v.sort();
            v
        };
        let base_id = git_stdout(root, &["merge-base", "base", "main"])?
            .trim()
            .to_owned();
        let tip_id = git_stdout(root, &["rev-parse", "main"])?.trim().to_owned();
        let base_row = all_ids
            .iter()
            .position(|id| id == &base_id)
            .ok_or("missing base row")?;
        let tip_row = all_ids
            .iter()
            .position(|id| id == &tip_id)
            .ok_or("missing tip row")?;

        let overwrite_cg = |bytes: &[u8]| -> Result<()> {
            let mut perms = std::fs::metadata(&cg_path)?.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            std::fs::set_permissions(&cg_path, perms)?;
            std::fs::write(&cg_path, bytes)?;
            Ok(())
        };

        // 1. Corrupt excluded merge-base OID in OIDL: both primary (`base..main`)
        //    and `use_rev_list` (`--left-right base...main`) with `needs_parents`
        //    must return `Ok(false)` and emit zero rows.
        let mut bad_oidl = good.clone();
        bad_oidl[oidl + base_row * width + width - 1] ^= 0x01;
        overwrite_cg(&bad_oidl)?;

        let repo = Repository::discover_history(root)?;
        let mut emitted = 0usize;
        let primary_ok = repo.try_stream_graph_log(
            &[BStr::new(b"base..main")],
            &RevListOptions::default(),
            false,
            true,
            |_| -> Result<()> {
                emitted += 1;
                Ok(())
            },
        )?;
        assert!(
            !primary_ok && emitted == 0,
            "{hash}: primary graph-log streamed corrupt excluded parent OID"
        );

        let revlist_ok = repo.try_stream_graph_log(
            &[BStr::new(b"base...main")],
            &RevListOptions {
                left_right: true,
                ..Default::default()
            },
            false,
            true,
            |_| -> Result<()> {
                emitted += 1;
                Ok(())
            },
        )?;
        assert!(
            !revlist_ok && emitted == 0,
            "{hash}: use_rev_list graph-log streamed corrupt excluded parent OID"
        );

        // 2. Corrupt tip's tree OID in CDAT: `use_rev_list` (`--left-right`)
        //    with `needs_tree = true` must re-verify entry rows and decline.
        let mut bad_tip_tree = good.clone();
        bad_tip_tree[cdat + tip_row * (width + 16) + 3] ^= 0x01;
        overwrite_cg(&bad_tip_tree)?;

        let repo = Repository::discover_history(root)?;
        let tip_ok = repo.try_stream_graph_log(
            &[BStr::new(b"base...main")],
            &RevListOptions {
                left_right: true,
                ..Default::default()
            },
            true,
            false,
            |_| -> Result<()> {
                emitted += 1;
                Ok(())
            },
        )?;
        assert!(
            !tip_ok && emitted == 0,
            "{hash}: use_rev_list graph-log trusted corrupt tip tree OID"
        );
    }
    Ok(())
}
