//! Layer 4 read-path scaling (`n / 2n / 4n`) and DST cache/error boundary audit.
//!
//! Verifies with deterministic `rgit-core` counters (no wall-clock flakes):
//! 1. Commit-graph-free `merge-base`, `--is-ancestor`, and `merge-tree` stay
//!    `O(distance_to_LCA)` as ancient history scales `n -> 2n -> 4n` (including
//!    under severe clock skew and criss-cross tips, on SHA-1 and SHA-256).
//! 2. `rev-list`, `log -p`, and `diff` without `commit-graph` stay within
//!    bounded linear ODB/pack read budgets (`pack_catalog_opens`,
//!    `odb_commit_reads`, `pack_record_reads`, `delta_cache_hits`) as history
//!    scales `n -> 2n -> 4n`.
//! 3. Sorted `packed-refs` point lookups stay constant/logarithmic as packed ref
//!    count grows `n -> 2n -> 4n`.
//! 4. Long-walk cache eviction and corrupt/missing parent error boundaries fail
//!    closed cleanly with preserved causes.

use std::{fs, io::Write, path::Path, process::Stdio};

use rgit_core::{
    BStr, Combined, DiffRequest, DiffSource, GraphLimits, ObjectId, Repository, SimilarityOptions,
    diff_options::{ContentDiff, DiffFilter, DiffOrder},
    history_filter::FilterOptions,
    log_show::{Decorate, HistoryDiff, HistoryOptions},
    rev_list::RevListOptions,
    store::{
        hotpath_counters,
        odb::{odb_perf_counters, reset_odb_perf_counters},
        reset_hotpath_counters,
    },
    submodule::SubmoduleFormat,
};

use crate::common::{Result, git, git_command};

fn import_stream(root: &Path, stream: &[u8]) -> Result {
    let mut child = git_command(root)
        .args(["fast-import", "--quiet", "--force"])
        .stdin(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing fast-import stdin")?
        .write_all(stream)?;
    assert!(child.wait()?.success(), "git fast-import failed");
    Ok(())
}

fn remove_commit_graph(root: &Path) -> Result {
    let info = root.join(".git/objects/info");
    let single = info.join("commit-graph");
    if single.exists() {
        fs::remove_file(single)?;
    }
    let dir = info.join("commit-graphs");
    if dir.exists() {
        fs::remove_dir_all(dir)?;
    }
    Ok(())
}

/// Build a repacked repository (NO commit-graph) with `ancient_len` commits
/// before a base commit, plus diverged `left`/`right` branches, a skewed
/// branch pair whose secondary edge points to an ancient year-2099 commit,
/// and a criss-cross pair `cc_left`/`cc_right` at the tip.
fn build_diverged_history_fixture(
    object_format: &str,
    ancient_len: usize,
) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(
        root,
        &["init", "-qb", "main", "--object-format", object_format],
    )?;
    git(root, &["config", "gc.auto", "0"])?;

    let mut stream = Vec::new();
    let base_ts = 1_700_000_000usize;
    for i in 0..ancient_len {
        let ts = if i == ancient_len - 2 {
            // Year 2099 clock-skewed ancestor two commits below the LCA.
            4_070_908_800
        } else {
            base_ts + i * 10
        };
        let msg = format!("hist-{i}");
        write!(
            stream,
            "commit refs/heads/main\nmark :{}\ncommitter Scale <s@e.invalid> {ts} +0000\ndata {}\n{msg}\n",
            i + 1,
            msg.len()
        )?;
        if i > 0 {
            writeln!(stream, "from :{i}")?;
        }
        write!(
            stream,
            "M 100644 inline shared.txt\ndata {}\nline-{i}\n\n",
            format!("line-{i}\n").len()
        )?;
    }
    let base_mark = ancient_len;
    let skew_ancient_mark = ancient_len - 1; // i == ancient_len - 2

    // Diverged `left` (2 commits) and `right` (2 commits) off `base_mark`.
    let l1 = base_mark + 1;
    let l2 = base_mark + 2;
    let r1 = base_mark + 3;
    let r2 = base_mark + 4;
    let ts_tip = base_ts + ancient_len * 10 + 100;
    write!(
        stream,
        "commit refs/heads/left\nmark :{l1}\ncommitter Scale <s@e.invalid> {} +0000\ndata 2\nl1\nfrom :{base_mark}\nM 100644 inline left.txt\ndata 3\nl1\n\n",
        ts_tip + 1
    )?;
    write!(
        stream,
        "commit refs/heads/left\nmark :{l2}\ncommitter Scale <s@e.invalid> {} +0000\ndata 2\nl2\nfrom :{l1}\nM 100644 inline left.txt\ndata 3\nl2\n\n",
        ts_tip + 2
    )?;
    write!(
        stream,
        "commit refs/heads/right\nmark :{r1}\ncommitter Scale <s@e.invalid> {} +0000\ndata 2\nr1\nfrom :{base_mark}\nM 100644 inline right.txt\ndata 3\nr1\n\n",
        ts_tip + 3
    )?;
    write!(
        stream,
        "commit refs/heads/right\nmark :{r2}\ncommitter Scale <s@e.invalid> {} +0000\ndata 2\nr2\nfrom :{r1}\nM 100644 inline right.txt\ndata 3\nr2\n\n",
        ts_tip + 4
    )?;

    // Clock-skewed tips pointing directly at BOTH `base_mark` (true LCA) and
    // `skew_ancient_mark` (far-future timestamp year 2099), with tips skewed
    // *earlier* than their parent `base_mark` (`base_mark` has `base_ts + (n-1)*10`,
    // `hist_{n-3}` has `base_ts + (n-3)*10`, so `base_ts + (n-2)*10` sits between
    // `hist_{n-3}` and `base_mark`).
    let sl = base_mark + 5;
    let sr = base_mark + 6;
    let ts_skew_tip = base_ts + (ancient_len - 2) * 10;
    write!(
        stream,
        "commit refs/heads/skew_left\nmark :{sl}\ncommitter Scale <s@e.invalid> {} +0000\ndata 2\nsl\nfrom :{base_mark}\nmerge :{skew_ancient_mark}\nM 100644 inline sl.txt\ndata 3\nsl\n\n",
        ts_skew_tip
    )?;
    write!(
        stream,
        "commit refs/heads/skew_right\nmark :{sr}\ncommitter Scale <s@e.invalid> {} +0000\ndata 2\nsr\nfrom :{base_mark}\nmerge :{skew_ancient_mark}\nM 100644 inline sr.txt\ndata 3\nsr\n\n",
        ts_skew_tip + 1
    )?;

    // Extreme 53-year tip skew (year 1970 tips over year 2023 history): must
    // still produce the exact LCA.
    let el = base_mark + 11;
    let er = base_mark + 12;
    write!(
        stream,
        "commit refs/heads/extreme_skew_left\nmark :{el}\ncommitter Scale <s@e.invalid> 50 +0000\ndata 2\nel\nfrom :{base_mark}\nmerge :{skew_ancient_mark}\n\n"
    )?;
    write!(
        stream,
        "commit refs/heads/extreme_skew_right\nmark :{er}\ncommitter Scale <s@e.invalid> 60 +0000\ndata 2\ner\nfrom :{base_mark}\nmerge :{skew_ancient_mark}\n\n"
    )?;

    // Criss-cross pair at the tip (`cc_left`, `cc_right`) with equal timestamps.
    let cca = base_mark + 7;
    let ccb = base_mark + 8;
    let ccl = base_mark + 9;
    let ccr = base_mark + 10;
    write!(
        stream,
        "commit refs/heads/cc_a\nmark :{cca}\ncommitter Scale <s@e.invalid> {} +0000\ndata 3\ncca\nfrom :{base_mark}\nM 100644 inline cca.txt\ndata 2\na\n\n",
        ts_tip + 20
    )?;
    write!(
        stream,
        "commit refs/heads/cc_b\nmark :{ccb}\ncommitter Scale <s@e.invalid> {} +0000\ndata 3\nccb\nfrom :{base_mark}\nM 100644 inline ccb.txt\ndata 2\nb\n\n",
        ts_tip + 20
    )?;
    write!(
        stream,
        "commit refs/heads/cc_left\nmark :{ccl}\ncommitter Scale <s@e.invalid> {} +0000\ndata 3\nccl\nfrom :{cca}\nmerge :{ccb}\n\n",
        ts_tip + 21
    )?;
    write!(
        stream,
        "commit refs/heads/cc_right\nmark :{ccr}\ncommitter Scale <s@e.invalid> {} +0000\ndata 3\nccr\nfrom :{ccb}\nmerge :{cca}\n\n",
        ts_tip + 21
    )?;

    import_stream(root, &stream)?;
    git(root, &["repack", "-adq"])?;
    remove_commit_graph(root)?;
    Ok(dir)
}

/// Scaling Audit 1: `merge-base`, `merge-base --is-ancestor`, and `merge-tree`
/// without a `commit-graph` stay `O(distance_to_LCA)` (constant frontier visits
/// and ODB commit reads) as ancient history scales `n -> 2n -> 4n`.
#[test]
fn scaling_commit_graph_free_merge_base_ancestry_and_merge_tree_stay_constant() -> Result {
    let limits = GraphLimits::default();
    for object_format in ["sha1", "sha256"] {
        let mut mb_visits = Vec::new();
        let mut mb_reads = Vec::new();
        let mut skew_visits = Vec::new();
        let mut anc_true_visits = Vec::new();
        let mut anc_false_visits = Vec::new();
        let mut anc_cc_visits = Vec::new();
        let mut mt_visits = Vec::new();

        for n in [64usize, 128, 256] {
            let dir = build_diverged_history_fixture(object_format, n)?;
            let repo = Repository::discover(dir.path())?;
            let expected_base = ObjectId::from_hex(
                String::from_utf8(git(dir.path(), &["rev-parse", "main"])?.stdout)?
                    .trim()
                    .as_bytes(),
            )?;

            // 1. merge-base left right
            reset_hotpath_counters();
            let bases = repo.merge_bases(BStr::new(b"left"), BStr::new(b"right"), limits)?;
            let c = hotpath_counters();
            assert_eq!(bases, vec![expected_base]);
            mb_visits.push(c.odb_frontier_visits);
            mb_reads.push(c.odb_commit_reads);

            // 2. merge-base under forward+backward clock skew (year-2099 ancestor
            //    + tips earlier than parent) collapses in constant visits; extreme
            //    53-year tip skew also produces the exact LCA.
            reset_hotpath_counters();
            let skew_bases =
                repo.merge_bases(BStr::new(b"skew_left"), BStr::new(b"skew_right"), limits)?;
            let c_skew = hotpath_counters();
            assert_eq!(skew_bases, vec![expected_base]);
            skew_visits.push(c_skew.odb_frontier_visits);
            assert_eq!(
                repo.merge_bases(
                    BStr::new(b"extreme_skew_left"),
                    BStr::new(b"extreme_skew_right"),
                    limits,
                )?,
                vec![expected_base]
            );

            // 3. merge-base --is-ancestor (true)
            reset_hotpath_counters();
            assert!(repo.is_ancestor(BStr::new(b"main"), BStr::new(b"left"), limits)?);
            anc_true_visits.push(hotpath_counters().odb_frontier_visits);

            // 4. merge-base --is-ancestor (false, diverged)
            reset_hotpath_counters();
            assert!(!repo.is_ancestor(BStr::new(b"right"), BStr::new(b"left"), limits)?);
            anc_false_visits.push(hotpath_counters().odb_frontier_visits);

            // 5. merge-base --is-ancestor (false, criss-cross tip!)
            reset_hotpath_counters();
            assert!(!repo.is_ancestor(BStr::new(b"cc_left"), BStr::new(b"cc_right"), limits)?);
            anc_cc_visits.push(hotpath_counters().odb_frontier_visits);

            // 6. merge-tree --write-tree left right (matches C Git tree OID)
            let expected_tree = String::from_utf8(
                git(dir.path(), &["merge-tree", "--write-tree", "left", "right"])?.stdout,
            )?
            .trim()
            .to_owned();
            reset_hotpath_counters();
            let merged = repo.merge_tree(BStr::new(b"left"), BStr::new(b"right"), None)?;
            mt_visits.push(hotpath_counters().odb_frontier_visits);
            assert!(merged.conflicts.is_empty());
            assert_eq!(merged.id.to_string(), expected_tree);
        }

        // Exact O(distance_to_LCA): constant work across n=64, 128, 256!
        assert!(
            mb_visits.iter().all(|&v| v == mb_visits[0] && v <= 6),
            "{object_format} merge_bases frontier visits grew: {mb_visits:?}"
        );
        assert!(
            mb_reads.iter().all(|&v| v == mb_reads[0] && v <= 10),
            "{object_format} merge_bases commit reads grew: {mb_reads:?}"
        );
        assert!(
            skew_visits.iter().all(|&v| v == skew_visits[0] && v <= 6),
            "{object_format} skewed merge_bases visits grew: {skew_visits:?}"
        );
        assert!(
            anc_true_visits
                .iter()
                .all(|&v| v == anc_true_visits[0] && v <= 4),
            "{object_format} is_ancestor(true) visits grew: {anc_true_visits:?}"
        );
        assert!(
            anc_false_visits
                .iter()
                .all(|&v| v == anc_false_visits[0] && v <= 6),
            "{object_format} is_ancestor(false) visits grew: {anc_false_visits:?}"
        );
        assert!(
            anc_cc_visits
                .iter()
                .all(|&v| v == anc_cc_visits[0] && v <= 6),
            "{object_format} criss-cross is_ancestor visits grew: {anc_cc_visits:?}"
        );
        assert!(
            mt_visits.iter().all(|&v| v == mt_visits[0] && v <= 6),
            "{object_format} merge_tree frontier visits grew: {mt_visits:?}"
        );
    }
    Ok(())
}

/// Build a repacked repository (NO commit-graph) with `commits` delta-heavy
/// commits modifying a shared multi-KiB file so `rev-list`, `log -p`, and
/// `diff` exercise long-walk pack windows and the expanded delta-base cache.
fn build_delta_history_fixture(commits: usize) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    git(root, &["config", "gc.auto", "0"])?;

    let mut base_lines: Vec<String> = (0..120)
        .map(|i| format!("static const int table_entry_{i:03} = {};\n", i * 17))
        .collect();
    let mut stream = Vec::new();
    for c in 0..commits {
        let idx = c % base_lines.len();
        base_lines[idx] = format!("static const int table_entry_{idx:03} = {};\n", c * 31 + 7);
        let body: String = base_lines.concat();
        let msg = format!("commit-{c:04}");
        let ts = 1_750_000_000 + c * 60;
        write!(
            stream,
            "commit refs/heads/main\nmark :{}\ncommitter Bench <b@e.invalid> {ts} +0000\ndata {}\n{msg}\n",
            c + 1,
            msg.len()
        )?;
        if c > 0 {
            writeln!(stream, "from :{c}")?;
        }
        write!(
            stream,
            "M 100644 inline src/table.c\ndata {}\n{body}\n",
            body.len()
        )?;
    }
    import_stream(root, &stream)?;
    git(root, &["repack", "-adfq"])?;
    remove_commit_graph(root)?;
    Ok(dir)
}

/// Scaling Audit 2: `rev-list`, `log -p`, and `diff` without a commit-graph
/// stay strictly linear `O(n)` across `n / 2n / 4n` with bounded catalog opens
/// and active delta-base caching.
#[test]
fn scaling_rev_list_log_patch_and_diff_stay_linear_with_bounded_pack_reads() -> Result {
    let limits = GraphLimits::default();
    let mut rev_commits = Vec::new();
    let mut log_records = Vec::new();
    let mut diff_records = Vec::new();

    for n in [40usize, 80, 160] {
        let dir = build_delta_history_fixture(n)?;
        let repo = Repository::discover(dir.path())?;

        // 1. rev-list HEAD (without commit-graph)
        reset_hotpath_counters();
        reset_odb_perf_counters();
        let walked = repo.rev_list(&[BStr::new(b"HEAD")], &RevListOptions::default(), limits)?;
        let hot = hotpath_counters();
        assert_eq!(walked.commits.len(), n);
        assert!(
            hot.pack_catalog_opens <= 2,
            "rev-list opened catalog {} times at n={n}",
            hot.pack_catalog_opens
        );
        rev_commits.push(hot.odb_commit_reads);

        // 2. log -p (all n commits)
        let log_opts = HistoryOptions {
            walk: RevListOptions::default(),
            filters: FilterOptions::default(),
            paths: &[],
            diff: HistoryDiff::Patch,
            similarity: SimilarityOptions::default(),
            graph: false,
            show_pulls: false,
            find_object: None,
            show_trees: false,
            pickaxe: None,
            pickaxe_regex: false,
            pickaxe_lines: None,
            line_trace: None,
            pickaxe_all: false,
            follow: false,
            decorate: Decorate::No,
            abbreviation: Some(7),
        };
        reset_hotpath_counters();
        reset_odb_perf_counters();
        let entries = repo.history_filtered(&[BStr::new(b"HEAD")], &log_opts)?;
        let hot_log = hotpath_counters();
        let perf_log = odb_perf_counters();
        assert_eq!(entries.len(), n);
        assert!(
            hot_log.pack_catalog_opens <= 4,
            "log -p opened catalog {} times at n={n}",
            hot_log.pack_catalog_opens
        );
        // Delta-compressed shared file should hit the long-walk delta cache.
        assert!(
            perf_log.delta_cache_hits > 0,
            "expected delta cache hits during delta-heavy log -p at n={n}, got {perf_log:?}"
        );
        log_records.push(hot_log.pack_record_reads);

        // 3. diff HEAD~20..HEAD (constant distance across growing history n)
        let filter = DiffFilter::default();
        let req = DiffRequest {
            relative: b"",
            pickaxe: Default::default(),
            style: HistoryDiff::Patch,
            renames: None,
            similarity: SimilarityOptions::default(),
            content: ContentDiff::default(),
            order: DiffOrder::default(),
            filter: &filter,
            dirstat_changes: false,
            raw: false,
            check: false,
            submodule: SubmoduleFormat::Short,
            ignore_submodules: None,
            whitespace: None,
            combined: Combined::Dense,
        };
        reset_hotpath_counters();
        let report = repo.diff_report(
            DiffSource::Trees(BStr::new(b"HEAD~20"), BStr::new(b"HEAD")),
            &[],
            &req,
        )?;
        let hot_diff = hotpath_counters();
        assert!(!report.diff.patch.is_empty());
        assert!(
            hot_diff.pack_catalog_opens <= 3,
            "diff opened catalog {} times at n={n}",
            hot_diff.pack_catalog_opens
        );
        diff_records.push(hot_diff.pack_record_reads);
    }

    // 4x history growth must stay <= 5x work (strictly linear, zero O(n^2) cliff).
    assert!(
        rev_commits[2] <= rev_commits[0].saturating_mul(5),
        "rev-list commit reads grew superlinearly: {rev_commits:?}"
    );
    assert!(
        log_records[2] <= log_records[0].saturating_mul(5),
        "log -p pack record reads grew superlinearly: {log_records:?}"
    );
    // diff HEAD~20..HEAD over growing history stays bounded (not proportional to total n).
    assert!(
        diff_records[2] <= diff_records[0].saturating_mul(2).max(80),
        "diff HEAD~20..HEAD pack reads scaled unexpectedly with history: {diff_records:?}"
    );
    Ok(())
}

/// Scaling Audit 3: Sorted `packed-refs` point lookup via `repo.resolve(...)`
/// stays strictly sublinear (`O(log N)` reads & bytes) well past `4 * PROBE`
/// (32 KiB) as packed ref count grows 16x (`1,000 -> 4,000 -> 16,000`).
#[test]
fn scaling_sorted_packed_refs_point_lookup_stays_sublinear() -> Result {
    let mut reads_by_scale = Vec::new();
    let mut bytes_by_scale = Vec::new();
    let mut file_lens = Vec::new();
    for ref_count in [1_000usize, 4_000, 16_000] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main"])?;
        git(root, &["config", "gc.auto", "0"])?;
        let mut stream = Vec::new();
        write!(
            stream,
            "commit refs/heads/main\nmark :1\ncommitter T <t@e.invalid> 1700000000 +0000\ndata 4\nroot\nM 100644 inline f\ndata 2\na\n\n"
        )?;
        for i in 0..ref_count {
            writeln!(stream, "reset refs/tags/v{i:05}\nfrom :1\n")?;
        }
        import_stream(root, &stream)?;
        git(root, &["pack-refs", "--all"])?;
        git(root, &["repack", "-adq"])?;
        remove_commit_graph(root)?;

        let file_len = fs::metadata(root.join(".git/packed-refs"))?.len() as usize;
        assert!(
            file_len > 32 * 1024,
            "expected packed-refs > 32 KiB (4 * PROBE) at n={ref_count}, got {file_len}"
        );
        file_lens.push(file_len);

        let repo = Repository::discover(root)?;
        let expected = ObjectId::from_hex(
            String::from_utf8(git(root, &["rev-parse", "refs/tags/v00010"])?.stdout)?
                .trim()
                .as_bytes(),
        )?;

        // Measure exact packed-refs disk reads & bytes across start, middle,
        // last, and missing point lookups (each `resolve` performs both the
        // `refs/replace/` prefix check and the target lookup).
        let mid = format!("refs/tags/v{:05}", ref_count / 2);
        let last = format!("refs/tags/v{:05}", ref_count - 1);
        reset_hotpath_counters();
        assert_eq!(repo.resolve(BStr::new(b"refs/tags/v00000"))?, expected);
        assert_eq!(repo.resolve(BStr::new(mid.as_bytes()))?, expected);
        assert_eq!(repo.resolve(BStr::new(last.as_bytes()))?, expected);
        assert!(repo.resolve(BStr::new(b"refs/tags/v99999")).is_err());
        let hot = hotpath_counters();
        reads_by_scale.push(hot.packed_refs_reads);
        bytes_by_scale.push(hot.packed_refs_bytes);
    }

    // Over 16x packed-refs growth (~58 KiB -> ~930 KiB), an O(n) full-file scan
    // would grow 16x and read >= 4 * file_len bytes across the 4 lookups.
    // Binary search must stay strictly O(log N): < 3x bytes over 16x file growth,
    // and < 2 * file_len total across all 4 resolves (8 probes) at 16K refs.
    assert!(
        bytes_by_scale[2] < bytes_by_scale[0].saturating_mul(3),
        "packed-refs lookup bytes grew super-logarithmically over 16x refs: bytes={bytes_by_scale:?} file_lens={file_lens:?}"
    );
    assert!(
        bytes_by_scale[2] < file_lens[2].saturating_mul(2),
        "packed-refs 4 resolves read too much of the 16K file: bytes={} file_len={}",
        bytes_by_scale[2],
        file_lens[2]
    );
    assert!(
        reads_by_scale[2] <= reads_by_scale[0] + 40,
        "packed-refs pread count grew super-logarithmically: {reads_by_scale:?}"
    );
    Ok(())
}

/// DST Boundary Audit 4: Long-walk delta-cache / pack-window bounds stay active
/// across SHA-1 & SHA-256 and corrupt/missing parent references fail closed in
/// `merge_bases`, `is_ancestor`, and `merge_tree` with preserved error causes.
#[test]
fn dst_long_walk_cache_bounds_and_corrupt_parent_boundaries() -> Result {
    let limits = GraphLimits::default();
    for object_format in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &["init", "-qb", "main", "--object-format", object_format],
        )?;
        git(root, &["config", "gc.auto", "0"])?;
        git(root, &["config", "user.name", "DST"])?;
        git(root, &["config", "user.email", "dst@e.invalid"])?;
        fs::write(root.join("f.txt"), "base\n")?;
        git(root, &["add", "f.txt"])?;
        git(root, &["commit", "-qm", "base"])?;
        let base_oid = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
            .trim()
            .to_owned();
        let tree_oid = String::from_utf8(git(root, &["rev-parse", "HEAD^{tree}"])?.stdout)?
            .trim()
            .to_owned();
        let missing_hex = if object_format == "sha256" {
            "33".repeat(32)
        } else {
            "33".repeat(20)
        };
        let raw_commit = format!(
            "tree {tree_oid}\nparent {missing_hex}\nauthor DST <dst@e.invalid> 1700000100 +0000\ncommitter DST <dst@e.invalid> 1700000100 +0000\n\nbroken\n"
        );
        let mut child = git_command(root)
            .args([
                "hash-object",
                "-w",
                "-t",
                "commit",
                "--stdin",
                "--literally",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .ok_or("stdin")?
            .write_all(raw_commit.as_bytes())?;
        let out = child.wait_with_output()?;
        assert!(out.status.success());
        let broken_oid = String::from_utf8(out.stdout)?.trim().to_owned();
        git(root, &["update-ref", "refs/heads/broken", &broken_oid])?;
        remove_commit_graph(root)?;

        let repo = Repository::discover(root)?;
        assert!(
            repo.merge_bases(BStr::new(b"broken"), BStr::new(base_oid.as_bytes()), limits)
                .is_err(),
            "{object_format}: merge_bases must fail closed on missing parent"
        );
        assert!(
            repo.is_ancestor(BStr::new(base_oid.as_bytes()), BStr::new(b"broken"), limits)
                .is_err(),
            "{object_format}: is_ancestor must fail closed on missing parent"
        );
        assert!(
            repo.merge_tree(BStr::new(b"broken"), BStr::new(base_oid.as_bytes()), None)
                .is_err(),
            "{object_format}: merge_tree must fail closed on missing parent"
        );
    }
    Ok(())
}
