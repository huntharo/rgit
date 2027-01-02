//! Wave 25 Lane 1 (`PWR-1359` / `W25-A`) deterministic `n`/`2n`/`4n` scaling,
//! work-count, and dual-hash (`SHA-1`/`SHA-256`) × dual-backend (`files`/`reftable`)
//! parity tests for the five short-command hot paths:
//! 1. `rev-list --first-parent HEAD~N..HEAD` (single-file `commit-graph` & unindexed)
//! 2. `log -n N --oneline` (`try_stream_oneline_log` + batch packed abbreviation)
//! 3. `tag --sort=-v:refname` (`fast_tag_list_sorted` + `packed_only_prefix_bytes`)
//! 4. `branch -a` (`fast_branch_listing` + direct `HEAD` + sorted `packed-refs` head)
//! 5. `for-each-ref` (default `%(objectname) %(objecttype)\t%(refname)` packed kind lookup)

use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, GraphLimits, Repository,
    log_show::Encoding,
    ref_format::{Format, RefQuery, RefSource},
    rev_list::RevListOptions,
    store::{hotpath_counters, reset_hotpath_counters},
};
use std::{fs, io::Write, path::Path, process::Stdio};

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

fn bulk_refs(root: &Path, lines: &str) -> Result {
    let mut child = git_command(root)
        .args(["update-ref", "--stdin"])
        .stdin(Stdio::piped())
        .spawn()?;
    {
        let stdin = child.stdin.as_mut().ok_or("stdin")?;
        stdin.write_all(lines.as_bytes())?;
    }
    assert!(child.wait()?.success());
    Ok(())
}

fn build_linear_history(root: &Path, hash: &str, backend: &str, commits: usize) -> Result {
    let mut init = vec!["init", "-q", "-b", "main", "--object-format", hash];
    if backend == "reftable" {
        init.extend(["--ref-format", "reftable"]);
    }
    git(root, &init)?;
    git(root, &["config", "user.name", "Wave25"])?;
    git(root, &["config", "user.email", "wave25@example.invalid"])?;
    let mut stream = String::new();
    for i in 1..=commits {
        let ts = 1_710_000_000 + i * 17;
        let msg = format!("commit number {i:04}\n\nbody {i}");
        let body = format!("data {i}\n");
        stream.push_str(&format!(
            "commit refs/heads/main\nmark :{i}\nauthor Wave25 <wave25@example.invalid> {ts} +0000\ncommitter Wave25 <wave25@example.invalid> {ts} +0000\ndata {}\n{msg}\n",
            msg.len()
        ));
        if i > 1 {
            stream.push_str(&format!("from :{}\n", i - 1));
        }
        stream.push_str(&format!(
            "M 100644 inline file.txt\ndata {}\n{body}\n",
            body.len()
        ));
    }
    fast_import(root, &stream)?;
    git(root, &["repack", "-adq"])?;
    Ok(())
}

#[test]
fn rev_list_first_parent_range_scales_o1_with_history_n_2n_4n() -> Result {
    for with_graph in [true, false] {
        let mut graph_visits = Vec::new();
        let mut frontier_visits = Vec::new();
        for n in [80usize, 160, 320] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            build_linear_history(root, "sha1", "files", n)?;
            if with_graph {
                git(root, &["commit-graph", "write", "--reachable"])?;
            }
            let expected = git(root, &["rev-list", "--first-parent", "HEAD~25..HEAD"])?;
            let repo = Repository::discover_history(root)?;
            reset_hotpath_counters();
            let list = repo.rev_list(
                &[BStr::new(b"HEAD~25..HEAD")],
                &RevListOptions {
                    first_parent: true,
                    ..Default::default()
                },
                GraphLimits::default(),
            )?;
            let work = hotpath_counters();
            let actual: String = list.commits.iter().map(|c| format!("{}\n", c.id)).collect();
            assert_eq!(
                actual.as_bytes(),
                expected.stdout,
                "n={n} graph={with_graph}"
            );
            if with_graph {
                assert_eq!(work.graph_visited_nodes, 25, "n={n} {work:?}");
                assert!(
                    work.odb_commit_reads <= 1,
                    "n={n}: expected bounded HEAD validation (<=1 commit read), got {work:?}"
                );
                assert_eq!(work.pack_catalog_opens, 1, "n={n} {work:?}");
                graph_visits.push(work.graph_visited_nodes);
            } else {
                assert!(work.odb_frontier_visits <= 26, "n={n} {work:?}");
                frontier_visits.push(work.odb_frontier_visits);
            }
        }
        if with_graph {
            assert_eq!(graph_visits, vec![25, 25, 25]);
        } else {
            assert_eq!(frontier_visits[0], frontier_visits[2]);
        }
    }
    Ok(())
}

#[test]
fn stream_oneline_log_scales_o1_with_history_n_2n_4n() -> Result {
    let mut commit_reads = Vec::new();
    for n in [80usize, 160, 320] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        build_linear_history(root, "sha1", "files", n)?;
        let expected = git(root, &["log", "-n", "20", "--oneline"])?;
        let repo = Repository::discover_history(root)?;
        reset_hotpath_counters();
        let mut out = Vec::new();
        let handled = repo.try_stream_oneline_log(
            &[],
            false,
            20,
            None,
            false,
            Encoding::Utf8,
            None,
            &mut out,
        )?;
        let work = hotpath_counters();
        assert!(handled, "expected fast oneline stream for n={n}");
        assert_eq!(out, expected.stdout, "oneline mismatch at n={n}");
        assert!(
            work.odb_commit_reads <= 25,
            "oneline log commit reads scaled unexpectedly at n={n}: {work:?}"
        );
        commit_reads.push(work.odb_commit_reads);
    }
    assert_eq!(
        commit_reads[0], commit_reads[2],
        "oneline log commit reads must stay constant from n to 4n: {commit_reads:?}"
    );
    Ok(())
}

#[test]
fn branch_listing_ignores_unrelated_packed_tags_n_2n_4n() -> Result {
    let mut packed_bytes = Vec::new();
    for n in [200usize, 400, 800] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        build_linear_history(root, "sha1", "files", 5)?;
        let head = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
            .trim()
            .to_owned();
        let mut updates = String::new();
        updates.push_str(&format!("create refs/heads/alpha {head}\n"));
        updates.push_str(&format!("create refs/remotes/origin/main {head}\n"));
        for i in 0..n {
            updates.push_str(&format!("create refs/tags/v1.{i:04} {head}\n"));
        }
        bulk_refs(root, &updates)?;
        git(
            root,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        )?;
        git(root, &["pack-refs", "--all"])?;

        let expected = git(root, &["branch", "-a"])?;
        let repo = Repository::discover_history(root)?;
        reset_hotpath_counters();
        let mut out = Vec::new();
        let handled = repo.fast_branch_listing(true, true, &mut out)?;
        let work = hotpath_counters();
        assert!(handled);
        assert_eq!(out, expected.stdout, "branch -a mismatch at n={n}");
        packed_bytes.push(work.packed_refs_bytes);
    }
    // `packed-refs` head page is 4 KiB; unrelated `refs/tags/` growth must not
    // cause `branch -a` to read the whole file.
    assert!(
        packed_bytes[2] <= 16_384 && packed_bytes[2] == packed_bytes[0],
        "branch -a packed-refs bytes grew with unrelated tags: {packed_bytes:?}"
    );
    Ok(())
}

#[test]
fn dual_hash_and_backend_parity_for_all_five_short_command_core_paths() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            build_linear_history(root, hash, backend, 65)?;

            // Add a merge commit, annotated tags, lightweight tags, and remote symref.
            let head = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
                .trim()
                .to_owned();
            let base = String::from_utf8(git(root, &["rev-parse", "HEAD~5"])?.stdout)?
                .trim()
                .to_owned();
            let merge_stream = format!(
                "commit refs/heads/side\nmark :1\nauthor Side <s@example.invalid> 1710005000 +0000\ncommitter Side <s@example.invalid> 1710005000 +0000\ndata 11\nside branch\nfrom {base}\nM 100644 inline side.txt\ndata 5\nside\n\n\
                 commit refs/heads/main\nmark :2\nauthor Main <m@example.invalid> 1710006000 +0000\ncommitter Main <m@example.invalid> 1710006000 +0000\ndata 12\nmerge commit\nfrom {head}\nmerge :1\nM 100644 inline side.txt\ndata 5\nside\n\n"
            );
            fast_import(root, &merge_stream)?;

            let main_oid = String::from_utf8(git(root, &["rev-parse", "refs/heads/main"])?.stdout)?
                .trim()
                .to_owned();
            let mut updates = format!(
                "create refs/remotes/origin/main {main_oid}\ncreate refs/remotes/origin/side {base}\n"
            );
            for i in 0..80usize {
                let tag_name = match i % 4 {
                    0 => format!("v{}.{}.0", i / 10, i % 10),
                    1 => format!("v{}.{}.0-rc1", i / 10, i % 10),
                    2 => format!("v{}.{}.10", i / 10, i % 10),
                    _ => format!("v{}.{}.2", i / 10, i % 10),
                };
                updates.push_str(&format!("create refs/tags/{tag_name} {main_oid}\n"));
            }
            bulk_refs(root, &updates)?;
            git(root, &["tag", "-a", "-m", "annotated release", "v9.0.0"])?;
            git(
                root,
                &[
                    "symbolic-ref",
                    "refs/remotes/origin/HEAD",
                    "refs/remotes/origin/main",
                ],
            )?;
            git(root, &["pack-refs", "--all"])?;
            git(root, &["repack", "-adq"])?;
            git(root, &["commit-graph", "write", "--reachable"])?;

            let repo = Repository::discover_history(root)?;

            // 1. rev-list --first-parent HEAD~50..HEAD
            let exp_rev = git(root, &["rev-list", "--first-parent", "HEAD~50..HEAD"])?;
            let act_rev = repo.rev_list(
                &[BStr::new(b"HEAD~50..HEAD")],
                &RevListOptions {
                    first_parent: true,
                    ..Default::default()
                },
                GraphLimits::default(),
            )?;
            let rev_bytes: String = act_rev
                .commits
                .iter()
                .map(|c| format!("{}\n", c.id))
                .collect();
            assert_eq!(
                rev_bytes.as_bytes(),
                exp_rev.stdout,
                "{hash}/{backend} rev-list"
            );

            // 2. log -n 50 --oneline
            let exp_log = git(root, &["log", "-n", "50", "--oneline"])?;
            let mut log_out = Vec::new();
            let log_ok = repo.try_stream_oneline_log(
                &[],
                false,
                50,
                None,
                false,
                Encoding::Utf8,
                None,
                &mut log_out,
            )?;
            assert!(log_ok, "{hash}/{backend} log fast path expected");
            assert_eq!(log_out, exp_log.stdout, "{hash}/{backend} log");

            // 3. tag --sort=-v:refname
            let exp_tag = git(root, &["tag", "--sort=-v:refname"])?;
            let mut tag_out = Vec::new();
            let tag_ok =
                repo.fast_tag_list_sorted(&["-v:refname".to_owned()], false, &mut tag_out)?;
            assert!(tag_ok, "{hash}/{backend} tag fast path expected");
            assert_eq!(tag_out, exp_tag.stdout, "{hash}/{backend} tag");

            // 4. branch -a
            let exp_br = git(root, &["branch", "-a"])?;
            let mut br_out = Vec::new();
            let br_ok = repo.fast_branch_listing(true, true, &mut br_out)?;
            assert!(br_ok, "{hash}/{backend} branch fast path expected");
            assert_eq!(br_out, exp_br.stdout, "{hash}/{backend} branch -a");

            // 5. for-each-ref (default format)
            let exp_fer = git(root, &["for-each-ref"])?;
            let fmt = Format::parse("%(objectname) %(objecttype)\t%(refname)")?;
            let mut warnings = Vec::new();
            let rows = repo.ref_rows_with_warnings(
                &RefQuery {
                    source: RefSource::All,
                    patterns: &[],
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
                    format: &fmt,
                    config_directory: Some(root),
                    config_overrides: &[],
                },
                &mut warnings,
            )?;
            assert!(
                warnings.is_empty(),
                "{hash}/{backend} warnings={}",
                warnings.len()
            );
            assert_eq!(
                rows.as_lines(),
                exp_fer.stdout,
                "{hash}/{backend} for-each-ref"
            );
        }
    }
    Ok(())
}

#[test]
fn for_each_ref_still_errors_on_missing_object_even_with_peeled_packed_ref() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    // Build 70 distinct commits (plus trees & blobs) so default `for-each-ref`
    // has >= 64 distinct packed OIDs and actually drives `resolve_packed_kinds_mmap`.
    build_linear_history(root, "sha1", "files", 70)?;
    let commits_raw = String::from_utf8(git(root, &["rev-list", "HEAD"])?.stdout)?;
    let commits: Vec<&str> = commits_raw.lines().collect();
    assert!(commits.len() >= 70);
    let head = commits[0];
    let head_tree = String::from_utf8(git(root, &["rev-parse", "HEAD^{tree}"])?.stdout)?
        .trim()
        .to_owned();
    let head_blob = String::from_utf8(git(root, &["rev-parse", "HEAD:file.txt"])?.stdout)?
        .trim()
        .to_owned();
    let mut updates = String::new();
    for (i, cid) in commits.iter().enumerate() {
        updates.push_str(&format!("create refs/tags/c{i:03} {cid}\n"));
    }
    updates.push_str(&format!("create refs/tags/kind-tree {head_tree}\n"));
    updates.push_str(&format!("create refs/tags/kind-blob {head_blob}\n"));
    bulk_refs(root, &updates)?;
    git(root, &["tag", "-a", "-m", "annotated", "kind-tag", head])?;
    git(root, &["pack-refs", "--all"])?;
    git(root, &["repack", "-adq"])?;

    let fmt = Format::parse("%(objectname) %(objecttype)\t%(refname)")?;
    // First verify mixed-kind (commit, tree, blob, tag) output matches C Git
    // byte-for-byte across >= 64 distinct packed targets.
    let expected_ok = git(root, &["for-each-ref"])?.stdout;
    let repo_ok = Repository::discover_history(root)?;
    let mut ok_warnings = Vec::new();
    let rows_ok = repo_ok.ref_rows_with_warnings(
        &RefQuery {
            source: RefSource::All,
            patterns: &[],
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
            format: &fmt,
            config_directory: Some(root),
            config_overrides: &[],
        },
        &mut ok_warnings,
    )?;
    assert!(ok_warnings.is_empty());
    assert_eq!(rows_ok.as_lines(), expected_ok.as_slice());

    // Now append a tag entry with a `^peeled` line pointing at a missing OID;
    // both C Git and rgit must fail on default `for-each-ref` (`%(objecttype)`).
    let packed_path = root.join(".git/packed-refs");
    let mut packed = fs::read(&packed_path)?;
    let bogus = "1111111111111111111111111111111111111111";
    packed.extend_from_slice(format!("{bogus} refs/tags/zzz-missing\n^{head}\n").as_bytes());
    fs::write(&packed_path, packed)?;

    let git_out = git_command(root).arg("for-each-ref").output()?;
    assert!(!git_out.status.success(), "git must fail on missing object");

    let repo = Repository::discover_history(root)?;
    let mut warnings = Vec::new();
    let res = repo.ref_rows_with_warnings(
        &RefQuery {
            source: RefSource::All,
            patterns: &[],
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
            format: &fmt,
            config_directory: Some(root),
            config_overrides: &[],
        },
        &mut warnings,
    );
    assert!(
        res.is_err(),
        "rgit for-each-ref must fail on missing tag OID even with ^peeled"
    );
    Ok(())
}

#[test]
fn rev_list_first_parent_merges_with_single_parent_tip_matches_git() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    let stream = "\
commit refs/heads/main\nmark :1\ncommitter A <a@b.test> 1700000001 +0000\ndata 2\nc1\nM 100644 inline f.txt\ndata 2\n1\n\
commit refs/heads/side\nmark :2\ncommitter A <a@b.test> 1700000002 +0000\ndata 2\nc2\nfrom :1\nM 100644 inline g.txt\ndata 2\n2\n\
commit refs/heads/main\nmark :3\ncommitter A <a@b.test> 1700000003 +0000\ndata 2\nc3\nfrom :1\nM 100644 inline f.txt\ndata 2\n3\n\
commit refs/heads/main\nmark :4\ncommitter A <a@b.test> 1700000004 +0000\ndata 2\nm1\nfrom :3\nmerge :2\nM 100644 inline f.txt\ndata 2\n4\n\
commit refs/heads/main\nmark :5\ncommitter A <a@b.test> 1700000005 +0000\ndata 2\nc5\nfrom :4\nM 100644 inline f.txt\ndata 2\n5\n";
    fast_import(root, stream)?;
    git(root, &["repack", "-adq"])?;
    git(root, &["commit-graph", "write", "--reachable"])?;

    let expected = git(
        root,
        &["rev-list", "--first-parent", "--merges", "HEAD~3..HEAD"],
    )?
    .stdout;
    let repo = Repository::discover_history(root)?;
    let list = repo.rev_list(
        &[BStr::new(b"HEAD~3..HEAD")],
        &RevListOptions {
            first_parent: true,
            merges: true,
            ..Default::default()
        },
        GraphLimits::default(),
    )?;
    let actual: String = list.commits.iter().map(|c| format!("{}\n", c.id)).collect();
    assert_eq!(actual.as_bytes(), expected.as_slice());
    Ok(())
}
