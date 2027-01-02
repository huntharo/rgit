//! Wave 24 Lane 3 (`PWR-1330` / `W24-C`) deterministic scaling, work-count,
//! and dual-hash / multi-backend Git-parity tests:
//! - Unindexed `rev-list --count` sequential pack-run walker (`n`/`2n`/`4n`
//!   work counts, `commit_run_hits` vs `pack_idx_searches`, adjacent `OFS_DELTA`
//!   tree skipping, header-only commit decode, and GraphLimits enforcement)
//! - Dual-hash (SHA-1 & SHA-256), `files` & `reftable`, loose precedence,
//!   annotated tags (commit & non-commit targets), alternates, `refs/replace`,
//!   and fail-closed corrupt `.idx` / corrupt commit-graph warning parity
//! - Adaptive `PointIndex` / `PointMidx` centered probes & bounded reads
//! - Commit-graph `merge-base`, `merge-base --all`, and `merge-tree` startup
//!   and seed-verification scan bounds

use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, Error, GraphLimits, ObjectId, Repository,
    rev_list::RevListOptions,
    store::{
        Oid,
        odb::{odb_perf_counters, reset_odb_perf_counters},
    },
};
use std::{fs, io::Write, path::Path, process::Stdio};

fn git_ok(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = git(root, args)?;
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn fast_import(root: &Path, stream: &str) -> Result {
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    {
        let stdin = child.stdin.as_mut().ok_or("stdin")?;
        stdin.write_all(stream.as_bytes())?;
    }
    assert!(child.wait()?.success());
    Ok(())
}

fn build_packed_history_with_delta_trees(root: &Path, hash: &str, commits: usize) -> Result {
    git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
    // Build a branchy history with a large changing directory tree so repacking
    // produces OFS_DELTA trees alongside packed commits (verifying sequential
    // commit pack runs never reconstruct adjacent delta trees).
    let mut stream = String::with_capacity(commits * 256);
    let mut main_tip = 0usize;
    let mut side_tip = 0usize;
    for i in 0..commits {
        let mark = i + 1;
        let ts = 1_700_000_000 + (i as u64) * 60;
        let on_side = i > 4 && i % 7 == 3;
        let is_merge = i > 8 && i % 11 == 0 && side_tip != 0;
        let branch = if on_side {
            "refs/heads/side"
        } else {
            "refs/heads/main"
        };
        stream.push_str(&format!("commit {branch}\nmark :{mark}\n"));
        stream.push_str(&format!(
            "author Wave24 <w24@example.invalid> {ts} +0000\ncommitter Wave24 <w24@example.invalid> {ts} +0000\n"
        ));
        let msg = format!("commit {i}\n\nbody line {i} for header-only validation\n");
        stream.push_str(&format!("data {}\n{msg}", msg.len()));
        if on_side {
            if side_tip != 0 {
                stream.push_str(&format!("from :{side_tip}\n"));
            } else if main_tip != 0 {
                stream.push_str(&format!("from :{main_tip}\n"));
            }
            side_tip = mark;
        } else {
            if main_tip != 0 {
                stream.push_str(&format!("from :{main_tip}\n"));
            }
            if is_merge {
                stream.push_str(&format!("merge :{side_tip}\n"));
            }
            main_tip = mark;
        }
        // Modify a file in a shared tree so trees delta-compress cleanly.
        let slot = i % 32;
        let payload = format!("content-{i}-{}", "x".repeat(120));
        stream.push_str(&format!(
            "M 100644 inline dir/file-{slot:02}.txt\ndata {}\n{payload}",
            payload.len()
        ));
    }
    stream.push_str("done\n");
    fast_import(root, &stream)?;
    // Ensure NO commit-graph exists; repack tightly into one pack.
    git(root, &["repack", "-ad", "-q"])?;
    let cg = root.join(".git/objects/info/commit-graph");
    if cg.exists() {
        fs::remove_file(cg)?;
    }
    Ok(())
}

fn git_count(root: &Path, args: &[&str]) -> Result<usize> {
    let mut full = vec!["rev-list", "--count"];
    full.extend_from_slice(args);
    let out = String::from_utf8(git_ok(root, &full)?)?;
    Ok(out.trim().parse()?)
}

#[test]
fn unindexed_rev_list_count_sequential_pack_run_scaling_n_2n_4n() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut run_hits = Vec::new();
        let mut idx_searches = Vec::new();

        for &n in &[128usize, 256, 512] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            build_packed_history_with_delta_trees(root, hash, n)?;
            let repo = Repository::discover_history(root)?;

            // Full HEAD count without commit-graph.
            let expected_head = git_count(root, &["HEAD"])?;
            reset_odb_perf_counters();
            let got_head = repo
                .rev_list_count(
                    &[BStr::new(b"HEAD")],
                    &RevListOptions::default(),
                    GraphLimits::default(),
                )?
                .ok_or("expected unindexed fast count for HEAD")?;
            let perf = odb_perf_counters();
            assert_eq!(got_head, expected_head, "{hash} n={n} HEAD count mismatch");
            run_hits.push(perf.commit_run_hits);
            idx_searches.push(perf.pack_idx_searches);

            // Adjacent delta-compressed trees must NEVER be reconstructed during commit runs.
            assert_eq!(
                perf.delta_cache_evictions, 0,
                "{hash} n={n}: commit walk must not pollute DeltaBaseCache: {perf:?}"
            );

            // Parity for --all, --first-parent, --merges, --no-merges, min/max parents.
            for (git_args, opts) in [
                (
                    vec!["--all"],
                    RevListOptions {
                        all: true,
                        ..Default::default()
                    },
                ),
                (
                    vec!["--first-parent", "HEAD"],
                    RevListOptions {
                        first_parent: true,
                        ..Default::default()
                    },
                ),
                (
                    vec!["--merges", "HEAD"],
                    RevListOptions {
                        merges: true,
                        ..Default::default()
                    },
                ),
                (
                    vec!["--no-merges", "HEAD"],
                    RevListOptions {
                        no_merges: true,
                        ..Default::default()
                    },
                ),
                (
                    vec!["--min-parents=2", "HEAD"],
                    RevListOptions {
                        min_parents: Some(2),
                        ..Default::default()
                    },
                ),
                (
                    vec!["--max-parents=1", "HEAD"],
                    RevListOptions {
                        max_parents: Some(1),
                        ..Default::default()
                    },
                ),
            ] {
                let expected = git_count(root, &git_args)?;
                let revs: Vec<&BStr> = if opts.all {
                    vec![]
                } else {
                    vec![BStr::new(b"HEAD")]
                };
                let got = repo
                    .rev_list_count(&revs, &opts, GraphLimits::default())?
                    .ok_or("expected unindexed fast count")?;
                assert_eq!(got, expected, "{hash} n={n} args={git_args:?}");
            }

            // Writing a commit-graph + setting core.commitGraph=false must still
            // use the unindexed fast path and match C Git exactly.
            git(root, &["commit-graph", "write", "--reachable"])?;
            git(root, &["config", "core.commitGraph", "false"])?;
            let repo_no_cg = Repository::discover(root)?;
            let got_no_cg = repo_no_cg
                .rev_list_count(
                    &[BStr::new(b"HEAD")],
                    &RevListOptions::default(),
                    GraphLimits::default(),
                )?
                .ok_or("expected unindexed fast count when core.commitGraph=false")?;
            assert_eq!(
                got_no_cg, expected_head,
                "{hash} n={n} core.commitGraph=false"
            );
        }

        // Deterministic n/2n/4n scaling assertions:
        // 1. Sequential pack-run hits grow linearly with n (most commits avoid `.idx` lookup).
        assert!(
            run_hits[0] >= 80 && run_hits[1] > run_hits[0] && run_hits[2] > run_hits[1],
            "{hash}: expected linear sequential pack-run hits across 128/256/512, got {run_hits:?}"
        );
        // 2. `.idx` searches stay strictly sub-linear (tiny fraction of commit count).
        assert!(
            idx_searches[2] <= 64,
            "{hash}: expected bounded `.idx` searches on 512-commit pack, got {idx_searches:?}"
        );
    }
    Ok(())
}

#[test]
fn unindexed_rev_list_count_loose_tags_alternates_replace_limits_and_corruption() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let mut init = vec!["init", "-q", "-b", "main", "--object-format", hash];
            if backend == "reftable" {
                init.extend(["--ref-format", "reftable"]);
            }
            git(root, &init)?;
            git(root, &["config", "user.name", "Wave24"])?;
            git(root, &["config", "user.email", "w24@example.invalid"])?;

            // Create 40 packed commits + 3 loose commits on top + annotated tag to
            // commit + annotated tag to blob (must be skipped in commit counts).
            for i in 0..40 {
                fs::write(root.join("f.txt"), format!("packed-{i}\n"))?;
                git(root, &["add", "f.txt"])?;
                git(root, &["commit", "-q", "-m", &format!("p{i}")])?;
            }
            git(root, &["repack", "-ad", "-q"])?;
            for i in 0..3 {
                fs::write(root.join("f.txt"), format!("loose-{i}\n"))?;
                git(root, &["add", "f.txt"])?;
                git(root, &["commit", "-q", "-m", &format!("l{i}")])?;
            }
            git(root, &["tag", "-a", "-m", "commit tag", "v-commit", "HEAD"])?;
            let blob_oid = String::from_utf8(git_ok(root, &["rev-parse", "HEAD:f.txt"])?)?
                .trim()
                .to_owned();
            git(root, &["tag", "-a", "-m", "blob tag", "v-blob", &blob_oid])?;

            let repo = Repository::discover_history(root)?;
            for (git_args, revs, opts) in [
                (
                    vec!["HEAD"],
                    vec![BStr::new(b"HEAD")],
                    RevListOptions::default(),
                ),
                (
                    vec!["--all"],
                    vec![],
                    RevListOptions {
                        all: true,
                        ..Default::default()
                    },
                ),
                (
                    vec!["v-commit"],
                    vec![BStr::new(b"v-commit")],
                    RevListOptions::default(),
                ),
                (
                    vec!["v-blob"],
                    vec![BStr::new(b"v-blob")],
                    RevListOptions::default(),
                ),
            ] {
                let expected = git_count(root, &git_args)?;
                let got = repo
                    .rev_list_count(&revs, &opts, GraphLimits::default())?
                    .ok_or("expected unindexed fast count")?;
                assert_eq!(got, expected, "{hash}/{backend} args={git_args:?}");
            }

            // GraphLimits enforcement must fail closed with Error::GraphLimit.
            let tight = GraphLimits {
                max_commits: 10,
                max_parent_links: 100,
            };
            let res = repo.rev_list_count(&[BStr::new(b"HEAD")], &RevListOptions::default(), tight);
            assert!(
                matches!(
                    res,
                    Err(Error::GraphLimit {
                        resource: "commits",
                        limit: 10
                    })
                ),
                "{hash}/{backend}: expected max_commits limit error, got {res:?}"
            );

            // Corrupt commit-graph must return Ok(None) so callers emit warning fallback.
            fs::create_dir_all(root.join(".git/objects/info"))?;
            fs::write(
                root.join(".git/objects/info/commit-graph"),
                b"CGPHbadcorrupt",
            )?;
            let repo_cg = Repository::discover_history(root)?;
            assert_eq!(
                repo_cg.rev_list_count(
                    &[BStr::new(b"HEAD")],
                    &RevListOptions::default(),
                    GraphLimits::default()
                )?,
                None,
                "{hash}/{backend}: corrupt commit-graph must return None for warning path"
            );
            fs::remove_file(root.join(".git/objects/info/commit-graph"))?;

            // `refs/replace/` replacement commit must fall back and match C Git.
            let tip_hex = String::from_utf8(git_ok(root, &["rev-parse", "HEAD"])?)?
                .trim()
                .to_owned();
            let root_hex =
                String::from_utf8(git_ok(root, &["rev-list", "--max-parents=0", "HEAD"])?)?
                    .trim()
                    .to_owned();
            git(root, &["replace", &tip_hex, &root_hex])?;
            let repo_rep = Repository::discover_history(root)?;
            assert_eq!(
                repo_rep.rev_list_count(
                    &[BStr::new(b"HEAD")],
                    &RevListOptions::default(),
                    GraphLimits::default()
                )?,
                None,
                "{hash}/{backend}: refs/replace must defer to replacement-aware walk"
            );
            git(root, &["replace", "-d", &tip_hex])?;

            // Alternates repository sharing objects from `root` (files ref storage).
            if backend == "files" {
                let alt_dir = tempfile::tempdir()?;
                let alt_root = alt_dir.path();
                git(
                    alt_root,
                    &["clone", "-q", "--shared", root.to_str().ok_or("utf8")?, "."],
                )?;
                let alt_repo = Repository::discover(alt_root)?;
                assert_eq!(
                    alt_repo
                        .rev_list_count(
                            &[BStr::new(b"HEAD")],
                            &RevListOptions::default(),
                            GraphLimits::default()
                        )?
                        .ok_or("expected count on shared alternate repo")?,
                    git_count(alt_root, &["HEAD"])?,
                    "{hash}/{backend}: alternates count mismatch"
                );
            }
        }
    }

    // Corrupt `.idx` CRC32 on the first looked-up commit must fail closed.
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    build_packed_history_with_delta_trees(root, "sha1", 32)?;
    let head_hex = String::from_utf8(git_ok(root, &["rev-parse", "HEAD"])?)?;
    let head_id = ObjectId::from_hex(head_hex.trim().as_bytes())?;
    let pack_dir = root.join(".git/objects/pack");
    let idx_path = fs::read_dir(&pack_dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| p.extension().and_then(|e| e.to_str()) == Some("idx"))
        .ok_or("missing idx")?;
    let mut bytes = fs::read(&idx_path)?;
    let start = 8 + 256 * 4;
    let count = u32::from_be_bytes(bytes[start - 4..start].try_into()?) as usize;
    let row = bytes[start..][..count * 20]
        .as_chunks::<20>()
        .0
        .iter()
        .position(|oid| oid.as_slice() == head_id.as_bytes())
        .ok_or("missing HEAD in idx")?;
    // Flip a CRC32 byte for HEAD's parent (the first commit looked up via `.idx`
    // inside walk_unindexed_positive_commits) and HEAD itself.
    bytes[start + count * 20 + 4 * row] ^= 0xff;
    let perms = fs::metadata(&idx_path)?.permissions();
    let mut writable = perms.clone();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        writable.set_mode(0o644);
    }
    fs::set_permissions(&idx_path, writable)?;
    fs::write(&idx_path, &bytes)?;

    let repo = Repository::discover(root)?;
    assert!(
        repo.rev_list_count(
            &[BStr::new(b"HEAD")],
            &RevListOptions::default(),
            GraphLimits::default()
        )
        .is_err(),
        "corrupt `.idx` CRC32 must fail closed"
    );
    Ok(())
}

#[test]
fn point_index_and_point_midx_centered_probe_scaling_and_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut point_bytes = Vec::new();
        for &n in &[3000usize, 6000] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
            let mut stream = String::with_capacity(n * 96);
            stream.push_str(
                "commit refs/heads/main\nmark :1\nauthor W <w@e.invalid> 1700000000 +0000\ncommitter W <w@e.invalid> 1700000000 +0000\ndata 4\ninit",
            );
            for i in 0..n {
                let body = format!("blob-payload-{i:06}\n");
                stream.push_str(&format!(
                    "M 100644 inline f/{:02}/b-{i:06}.txt\ndata {}\n{body}",
                    i % 32,
                    body.len()
                ));
            }
            stream.push_str("done\n");
            fast_import(root, &stream)?;
            git(root, &["repack", "-ad", "-q"])?;
            git(root, &["multi-pack-index", "write"])?;

            let rev_out = String::from_utf8(git_ok(root, &["rev-list", "--objects", "--all"])?)?;
            let oids: Vec<Oid> = rev_out
                .lines()
                .filter_map(|line| line.split_whitespace().next())
                .map(|hex| Oid::from_hex(hex.as_bytes()).map_err(rgit_core::store::Error::from))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            assert!(oids.len() >= n);

            let db = rgit_core::store::Repository::discover(root)?.object_database()?;
            let mut session = db.open_session();
            reset_odb_perf_counters();
            // Probe 128 spread-out objects on a short session (must stay bounded,
            // never eagerly promoting the entire index).
            let step = (oids.len() / 128).max(1);
            for &id in oids.iter().step_by(step).take(128) {
                let obj = session.read(id)?;
                assert!(!obj.data.is_empty() || obj.kind == rgit_core::store::ObjectKind::Blob);
            }
            let perf = odb_perf_counters();
            assert_eq!(
                perf.point_resident_bytes, 0,
                "{hash} n={n}: short 128-lookup walk must not promote index"
            );
            assert!(
                perf.point_index_bytes > 0,
                "{hash} n={n}: expected PointIndex/PointMidx positional reads"
            );
            point_bytes.push(perf.point_index_bytes);

            // Wider read session reads 256 objects cleanly with 100% hash verification.
            let mut wider = db.open_session();
            for &id in oids.iter().take(256) {
                let _ = wider.read(id)?;
            }
        }
        assert!(
            point_bytes[1] <= point_bytes[0].saturating_mul(3) + 65536,
            "{hash}: point_index_bytes must stay bounded across 2x scale: {point_bytes:?}"
        );
    }
    Ok(())
}

#[test]
fn commit_graph_merge_base_and_merge_tree_parity_and_bounded_seed_scans() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let mut init = vec!["init", "-q", "-b", "main", "--object-format", hash];
            if backend == "reftable" {
                init.extend(["--ref-format", "reftable"]);
            }
            git(root, &init)?;
            git(root, &["config", "user.name", "Wave24"])?;
            git(root, &["config", "user.email", "w24@example.invalid"])?;

            // Create 60 base commits, then fork two branches of 25 commits each.
            let mut stream = String::new();
            let mut mark = 1usize;
            for i in 0..60 {
                let ts = 1_700_000_000 + (i as u64) * 60;
                stream.push_str(&format!(
                    "commit refs/heads/main\nmark :{mark}\nauthor W <w@e.invalid> {ts} +0000\ncommitter W <w@e.invalid> {ts} +0000\ndata 6\nb{i:04}\n"
                ));
                if mark > 1 {
                    stream.push_str(&format!("from :{}\n", mark - 1));
                }
                stream.push_str(&format!("M 100644 inline base.txt\ndata 6\nv{i:04}\n"));
                mark += 1;
            }
            let fork_mark = mark - 1;
            let mut left_mark = fork_mark;
            for i in 0..25 {
                let ts = 1_700_010_000 + (i as u64) * 60;
                stream.push_str(&format!(
                    "commit refs/heads/left\nmark :{mark}\nauthor W <w@e.invalid> {ts} +0000\ncommitter W <w@e.invalid> {ts} +0000\ndata 6\nl{i:04}\nfrom :{left_mark}\nM 100644 inline left.txt\ndata 6\nl{i:04}\n"
                ));
                left_mark = mark;
                mark += 1;
            }
            let mut right_mark = fork_mark;
            for i in 0..25 {
                let ts = 1_700_020_000 + (i as u64) * 60;
                stream.push_str(&format!(
                    "commit refs/heads/right\nmark :{mark}\nauthor W <w@e.invalid> {ts} +0000\ncommitter W <w@e.invalid> {ts} +0000\ndata 6\nr{i:04}\nfrom :{right_mark}\nM 100644 inline right.txt\ndata 6\nr{i:04}\n"
                ));
                right_mark = mark;
                mark += 1;
            }
            stream.push_str("done\n");
            fast_import(root, &stream)?;
            git(root, &["repack", "-ad", "-q"])?;
            git(
                root,
                &["commit-graph", "write", "--reachable", "--changed-paths"],
            )?;

            let left_hex = String::from_utf8(git_ok(root, &["rev-parse", "refs/heads/left"])?)?;
            let right_hex = String::from_utf8(git_ok(root, &["rev-parse", "refs/heads/right"])?)?;
            let expected_base = String::from_utf8(git_ok(
                root,
                &["merge-base", left_hex.trim(), right_hex.trim()],
            )?)?;
            let expected_all = String::from_utf8(git_ok(
                root,
                &["merge-base", "--all", left_hex.trim(), right_hex.trim()],
            )?)?;
            let expected_tree = String::from_utf8(git_ok(
                root,
                &[
                    "merge-tree",
                    "--write-tree",
                    left_hex.trim(),
                    right_hex.trim(),
                ],
            )?)?;

            let repo = Repository::discover_history(root)?;
            reset_odb_perf_counters();
            let got_base = repo.merge_base(
                BStr::new(left_hex.trim().as_bytes()),
                BStr::new(right_hex.trim().as_bytes()),
                GraphLimits::default(),
            )?;
            let perf = odb_perf_counters();
            assert_eq!(
                got_base.map(|id| format!("{id}")).as_deref(),
                Some(expected_base.trim()),
                "{hash}/{backend}: merge-base mismatch"
            );
            // Bounded seed verification: 2 roots + 1 base = at most ~8 `.idx` searches.
            assert!(
                perf.pack_idx_searches <= 8,
                "{hash}/{backend}: merge-base seed verification must stay O(1), got {perf:?}"
            );

            let got_all = repo.merge_bases(
                BStr::new(left_hex.trim().as_bytes()),
                BStr::new(right_hex.trim().as_bytes()),
                GraphLimits::default(),
            )?;
            let got_all_hex: Vec<String> = got_all.iter().map(|id| format!("{id}")).collect();
            let expected_all_hex: Vec<String> =
                expected_all.lines().map(ToOwned::to_owned).collect();
            assert_eq!(
                got_all_hex, expected_all_hex,
                "{hash}/{backend}: merge-base --all mismatch"
            );

            if backend == "files" {
                let mt = Repository::discover(root)?.merge_tree(
                    BStr::new(left_hex.trim().as_bytes()),
                    BStr::new(right_hex.trim().as_bytes()),
                    Default::default(),
                )?;
                assert!(mt.conflicts.is_empty());
                assert_eq!(
                    format!("{}", mt.id),
                    expected_tree.trim(),
                    "{hash}/{backend}: merge-tree mismatch"
                );
            }
        }
    }
    Ok(())
}
