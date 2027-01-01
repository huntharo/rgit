//! Wave 22 Lane 1 deterministic work-count, scaling, and dual-hash (SHA-1 &
//! SHA-256) Git-parity regression tests for commit-graph paging/interpolation,
//! path-log, combined merge diff batching, describe tag deferral/adaptive
//! BitSet lookup, merge-tree untouched skipping, and short rev-list/log floors.

use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, GraphLimits, Repository,
    combined_diff::CombinedHistory,
    describe::DescribeOptions,
    log_show::{Decorate, HistoryDiff, HistoryOptions, MergeDiff, ShowDiff},
    rev_list::{Order, RevListOptions},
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
fn wave22_describe_tags_lightweight_deferral_and_adaptive_bitset_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;

        // Build 340 commits with 300 tags (> EAGER_TAG_LIMIT = 256) mixing
        // lightweight tags, annotated tags, and ties on the same commit so
        // both `collect_tags` deferral and `nearest_in_graph` adaptive sorted
        // OID -> BitSet translation are exercised in both SHA-1 and SHA-256.
        let mut stream = Vec::new();
        for i in 1..=340usize {
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{i}\ncommitter A <a@b.test> {} +0000\ndata 4\nc{i:03}",
                1_700_000_000 + i * 10
            )?;
            writeln!(
                stream,
                "M 100644 inline f.txt\ndata {}\nv{i}\n",
                i.to_string().len() + 2
            )?;
            // 290 lightweight tags on commits 1..=290
            if i <= 290 {
                writeln!(stream, "reset refs/tags/lw-{i:03}\nfrom :{i}")?;
            }
            // Annotated tag tying with lightweight tag on commit 250
            if i == 250 {
                writeln!(
                    stream,
                    "tag ann-250\nfrom :{i}\ntagger A <a@b.test> {} +0000\ndata 4\nmsg\n",
                    1_700_010_000
                )?;
            }
            // Two annotated tags with different tagger dates tying on commit 200
            if i == 200 {
                writeln!(
                    stream,
                    "tag ann-200-old\nfrom :{i}\ntagger A <a@b.test> {} +0000\ndata 4\nold\n",
                    1_700_005_000
                )?;
                writeln!(
                    stream,
                    "tag ann-200-new\nfrom :{i}\ntagger A <a@b.test> {} +0000\ndata 4\nnew\n",
                    1_700_009_000
                )?;
            }
            // Additional annotated tags on commits 10..=20
            if (10..=20).contains(&i) {
                writeln!(
                    stream,
                    "tag ann-{i:03}\nfrom :{i}\ntagger A <a@b.test> {} +0000\ndata 4\nmsg\n",
                    1_700_000_000 + i * 10
                )?;
            }
        }
        run_fast_import(root, &stream)?;
        git(root, &["pack-refs", "--all"])?;
        git(root, &["repack", "-adf", "--window=0"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;

        let repo = Repository::discover_history(root)?;

        // 1) `describe --tags HEAD` (distance = 50 from lw-290, > 300 total tags)
        let git_tags = git_stdout(root, &["describe", "--tags", "HEAD"])?;
        reset_hotpath_counters();
        let rgit_tags = String::from_utf8(repo.describe(
            Some(BStr::new(b"HEAD")),
            &DescribeOptions {
                tags: true,
                ..Default::default()
            },
        )?)?;
        assert_eq!(rgit_tags, git_tags.trim(), "{hash} describe --tags HEAD");

        // 2) `describe --tags HEAD~90` (exact tie between lw-250 and ann-250: annotated wins!)
        let git_tie = git_stdout(root, &["describe", "--tags", "HEAD~90"])?;
        let rgit_tie = String::from_utf8(repo.describe(
            Some(BStr::new(b"HEAD~90")),
            &DescribeOptions {
                tags: true,
                ..Default::default()
            },
        )?)?;
        assert_eq!(rgit_tie, git_tie.trim(), "{hash} describe --tags tie");

        // 3) `describe HEAD` (annotated only: reaches ann-250 at distance 90, > adaptive threshold 64)
        let git_ann = git_stdout(root, &["describe", "HEAD"])?;
        let rgit_ann = String::from_utf8(
            repo.describe(Some(BStr::new(b"HEAD")), &DescribeOptions::default())?,
        )?;
        assert_eq!(rgit_ann, git_ann.trim(), "{hash} describe annotated HEAD");

        // 4) `describe --tags HEAD~140` (two annotated tags tie on commit 200: newer tagger date wins!)
        let git_ann_tie = git_stdout(root, &["describe", "--tags", "HEAD~140"])?;
        let rgit_ann_tie = String::from_utf8(repo.describe(
            Some(BStr::new(b"HEAD~140")),
            &DescribeOptions {
                tags: true,
                ..Default::default()
            },
        )?)?;
        assert_eq!(
            rgit_ann_tie,
            git_ann_tie.trim(),
            "{hash} describe annotated tie"
        );
    }
    Ok(())
}

#[test]
fn wave22_combined_diff_batched_mixed_octopus_and_shared_trees_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;

        // Build 36 two-parent merges interspersed with 3 three-parent octopus
        // merges so `CombinedHistory::pairs_indexed` executes in one parallel
        // work-stealing pass with `SharedTrees` without splitting on octopuses.
        let mut stream = Vec::new();
        writeln!(
            stream,
            "commit refs/heads/main\nmark :1\ncommitter A <a@b.test> 1700000000 +0000\ndata 4\ninit"
        )?;
        for d in 0..8 {
            writeln!(stream, "M 100644 inline dir{d}/shared.txt\ndata 5\nbase\n")?;
        }
        writeln!(stream, "M 100644 inline conflict.txt\ndata 5\nbase\n")?;

        let mut next_mark = 2usize;
        let mut main_tip = 1usize;
        let mut ts = 1_700_000_010usize;
        for step in 0..39usize {
            // Side branch 1 modifies conflict.txt and a unique file.
            let side1 = next_mark;
            next_mark += 1;
            ts += 10;
            writeln!(
                stream,
                "commit refs/heads/side1\nmark :{side1}\ncommitter A <a@b.test> {ts} +0000\ndata 3\ns1\nfrom :{main_tip}"
            )?;
            let c1 = format!("s1-{step}\n");
            writeln!(
                stream,
                "M 100644 inline conflict.txt\ndata {}\n{c1}M 100644 inline dir0/s1_{step}.txt\ndata {}\n{c1}",
                c1.len(),
                c1.len()
            )?;

            // Mainline commit also modifies conflict.txt so the merge is non-trivial.
            let m_pre = next_mark;
            next_mark += 1;
            ts += 10;
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{m_pre}\ncommitter A <a@b.test> {ts} +0000\ndata 3\nmp\nfrom :{main_tip}"
            )?;
            let cm = format!("mp-{step}\n");
            writeln!(
                stream,
                "M 100644 inline conflict.txt\ndata {}\n{cm}M 100644 inline dir1/m_{step}.txt\ndata {}\n{cm}",
                cm.len(),
                cm.len()
            )?;

            let is_octopus = step == 10 || step == 20 || step == 30;
            let side2 = if is_octopus {
                let m = next_mark;
                next_mark += 1;
                ts += 10;
                writeln!(
                    stream,
                    "commit refs/heads/side2\nmark :{m}\ncommitter A <a@b.test> {ts} +0000\ndata 3\ns2\nfrom :{main_tip}"
                )?;
                let c2 = format!("s2-{step}\n");
                writeln!(
                    stream,
                    "M 100644 inline conflict.txt\ndata {}\n{c2}M 100644 inline dir2/s2_{step}.txt\ndata {}\n{c2}",
                    c2.len(),
                    c2.len()
                )?;
                Some(m)
            } else {
                None
            };

            let merge = next_mark;
            next_mark += 1;
            ts += 10;
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{merge}\ncommitter A <a@b.test> {ts} +0000\ndata 4\nmrg\nfrom :{m_pre}\nmerge :{side1}"
            )?;
            if let Some(s2) = side2 {
                writeln!(stream, "merge :{s2}")?;
            }
            let res = format!("res-{step}\n");
            writeln!(
                stream,
                "M 100644 inline conflict.txt\ndata {}\n{res}M 100644 inline dir0/s1_{step}.txt\ndata {}\n{c1}",
                res.len(),
                c1.len()
            )?;
            if side2.is_some() {
                let c2 = format!("s2-{step}\n");
                writeln!(
                    stream,
                    "M 100644 inline dir2/s2_{step}.txt\ndata {}\n{c2}",
                    c2.len()
                )?;
            }
            main_tip = merge;
        }
        run_fast_import(root, &stream)?;
        git(root, &["repack", "-adf", "--window=0"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;

        let repo = Repository::discover_history(root)?;
        let (entries, _) = repo.history_diff_report(
            &[BStr::new(b"main")],
            HistoryOptions {
                walk: RevListOptions {
                    merges: true,
                    ..Default::default()
                },
                filters: Default::default(),
                paths: &[],
                diff: HistoryDiff::None,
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
            },
            None,
            None,
            MergeDiff::FullCombined,
        )?;
        assert_eq!(entries.len(), 39, "{hash} expected 39 merges");
        let two_parent: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.display_parents.len() == 2)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(two_parent.len(), 36, "{hash} expected 36 two-parent merges");

        let selection = ShowDiff {
            style: HistoryDiff::None,
            paths: &[],
            similarity: rgit_core::SimilarityOptions {
                history_renames: Some(false),
                ..Default::default()
            },
            filter: None,
        };
        reset_hotpath_counters();
        let mut combined = CombinedHistory::new(&repo);
        let batched = combined
            .pairs_indexed(&entries, &two_parent, &selection)?
            .ok_or("expected batched two-parent pairs")?;
        assert_eq!(batched.len(), 36);
        let counts = hotpath_counters();
        // Verify SharedTrees deduplicates repeated trees across the 36
        // two-parent merges instead of re-reading unchanged subtrees per merge.
        assert!(
            counts.pack_record_reads <= 260,
            "{hash} expected SharedTrees deduplication across 36 merges, got {} pack reads",
            counts.pack_record_reads
        );
        // Verify every two-parent merge produces exact combined rows matching
        // `combined.rows(entry, &selection)` and containing `conflict.txt`.
        for (&idx, rows) in two_parent.iter().zip(&batched) {
            let serial = combined.rows(&entries[idx], &selection)?;
            assert_eq!(rows.len(), serial.len(), "{hash} merge idx={idx}");
            assert!(
                rows.iter().any(|r| r.path() == b"conflict.txt"),
                "{hash} merge idx={idx} missing conflict.txt"
            );
            for (a, b) in rows.iter().zip(&serial) {
                assert_eq!(a.path(), b.path());
                assert_eq!(
                    a.statuses().collect::<Vec<_>>(),
                    b.statuses().collect::<Vec<_>>()
                );
            }
        }
    }
    Ok(())
}

#[test]
fn wave22_merge_tree_untouched_scaling_and_dir_rename_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        // Part A: Scaling check at n = 100 / 200 / 400 untouched files when
        // `left` deletes a file (no additions on `left`) and `right` adds a
        // file (no deletions on `right`). `may_need_unchanged` stays false so
        // ODB reads stay O(1) independent of untouched file count.
        let mut reads = Vec::new();
        for dirs in [10usize, 20, 40] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(root, &["init", "-qb", "base", "--object-format", hash])?;
            let mut stream = Vec::new();
            writeln!(
                stream,
                "commit refs/heads/base\nmark :1\ncommitter A <a@b.test> 1700000000 +0000\ndata 4\nbase"
            )?;
            for d in 0..dirs {
                for f in 0..10 {
                    let body = format!("v{d}_{f}\n");
                    writeln!(
                        stream,
                        "M 100644 inline pkg/d{d:03}/f{f:02}.txt\ndata {}\n{body}",
                        body.len()
                    )?;
                }
            }
            writeln!(
                stream,
                "commit refs/heads/left\nmark :2\ncommitter A <a@b.test> 1700000100 +0000\ndata 4\nleft\nfrom :1\nD pkg/d000/f00.txt"
            )?;
            writeln!(
                stream,
                "commit refs/heads/right\nmark :3\ncommitter A <a@b.test> 1700000200 +0000\ndata 5\nright\nfrom :1\nM 100644 inline pkg/d001/added.txt\ndata 4\nnew\n"
            )?;
            run_fast_import(root, &stream)?;
            git(root, &["repack", "-adf", "--window=0"])?;

            let git_tree = git_stdout(root, &["merge-tree", "--write-tree", "left", "right"])?;
            let repo = Repository::discover_history(root)?;
            reset_hotpath_counters();
            let merged = repo.merge_tree(BStr::new(b"left"), BStr::new(b"right"), None)?;
            let counts = hotpath_counters();
            assert!(merged.conflicts.is_empty(), "{hash} dirs={dirs}");
            assert_eq!(merged.id.to_string(), git_tree.trim(), "{hash} dirs={dirs}");
            reads.push(counts.pack_record_reads);
        }
        assert!(
            reads[2] <= reads[0] + 4,
            "{hash} merge-tree reads must stay O(1) across 10x/20x/40x untouched dirs: {reads:?}"
        );

        // Part B: True directory rename (`left_has_del && left_has_add &&
        // right_has_add`) still triggers `may_need_unchanged` and matches Git
        // byte-for-byte while skipping redundant header checks on untouched dirs.
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "base", "--object-format", hash])?;
        let mut stream = Vec::new();
        writeln!(
            stream,
            "commit refs/heads/base\nmark :1\ncommitter A <a@b.test> 1700000000 +0000\ndata 4\nbase"
        )?;
        for f in 0..4 {
            let body = format!("unique-content-line-for-rename-detection-{f}\n");
            writeln!(
                stream,
                "M 100644 inline old_dir/file_{f}.txt\ndata {}\n{body}",
                body.len()
            )?;
        }
        for d in 0..20 {
            writeln!(
                stream,
                "M 100644 inline untouched_{d:02}/keep.txt\ndata 5\nkeep\n"
            )?;
        }
        writeln!(
            stream,
            "commit refs/heads/left\nmark :2\ncommitter A <a@b.test> 1700000100 +0000\ndata 4\nleft\nfrom :1"
        )?;
        for f in 0..4 {
            let body = format!("unique-content-line-for-rename-detection-{f}\n");
            writeln!(
                stream,
                "D old_dir/file_{f}.txt\nM 100644 inline new_dir/file_{f}.txt\ndata {}\n{body}",
                body.len()
            )?;
        }
        writeln!(
            stream,
            "commit refs/heads/right\nmark :3\ncommitter A <a@b.test> 1700000200 +0000\ndata 5\nright\nfrom :1\nM 100644 inline old_dir/extra.txt\ndata 6\nextra\n"
        )?;
        run_fast_import(root, &stream)?;
        git(root, &["config", "merge.directoryRenames", "true"])?;
        git(root, &["repack", "-adf", "--window=0"])?;

        let git_tree = git_stdout(root, &["merge-tree", "--write-tree", "left", "right"])?;
        let repo = Repository::discover_history(root)?;
        let merged = repo.merge_tree(BStr::new(b"left"), BStr::new(b"right"), None)?;
        assert!(merged.conflicts.is_empty(), "{hash} dir rename clean");
        assert_eq!(
            merged.id.to_string(),
            git_tree.trim(),
            "{hash} dir rename parity"
        );
    }
    Ok(())
}

#[test]
fn wave22_existing_revisions_topo_and_first_parent_dual_hash_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;

        let mut stream = Vec::new();
        for i in 1..=120usize {
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{i}\ncommitter A <a@b.test> {} +0000\ndata 4\nc{i:03}",
                1_700_000_000 + i * 10
            )?;
            if i == 60 {
                writeln!(stream, "from :59")?;
            }
            if i > 10 && i % 15 == 0 {
                writeln!(stream, "merge :{}", i - 5)?;
            }
            let body = format!("line-{i}\n");
            writeln!(
                stream,
                "M 100644 inline src/main.rs\ndata {}\n{body}",
                body.len()
            )?;
        }
        run_fast_import(root, &stream)?;
        git(root, &["repack", "-adf", "--window=0"])?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;

        let repo = Repository::discover_history(root)?;

        // 1) `existing_revisions` drops missing range while preserving valid refs.
        let kept = repo.existing_revisions(&[
            BStr::new(b"refs/heads/absent-w22..HEAD"),
            BStr::new(b"HEAD"),
            BStr::new(b"refs/heads/main"),
        ])?;
        assert_eq!(
            kept,
            vec![BStr::new(b"HEAD"), BStr::new(b"refs/heads/main")]
        );

        // 2) `rev-list --topo-order -n 40 HEAD` matches Git byte-for-byte.
        let git_topo = git_stdout(root, &["rev-list", "--topo-order", "-n", "40", "HEAD"])?;
        let rgit_topo = repo
            .rev_list(
                &[BStr::new(b"HEAD")],
                &RevListOptions {
                    order: Order::Topo,
                    max_count: Some(40),
                    ..Default::default()
                },
                GraphLimits::default(),
            )?
            .commits
            .into_iter()
            .map(|c| format!("{}\n", c.id))
            .collect::<String>();
        assert_eq!(rgit_topo, git_topo, "{hash} topo-order -n 40");

        // 3) `rev-list --first-parent HEAD~30..HEAD` matches Git byte-for-byte.
        let git_fp = git_stdout(root, &["rev-list", "--first-parent", "HEAD~30..HEAD"])?;
        let rgit_fp = repo
            .rev_list(
                &[BStr::new(b"HEAD~30..HEAD")],
                &RevListOptions {
                    first_parent: true,
                    ..Default::default()
                },
                GraphLimits::default(),
            )?
            .commits
            .into_iter()
            .map(|c| format!("{}\n", c.id))
            .collect::<String>();
        assert_eq!(rgit_fp, git_fp, "{hash} first-parent HEAD~30..HEAD");
    }
    Ok(())
}
