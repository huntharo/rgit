//! Wave 20 deterministic work-count, n -> 2n -> 4n scaling, and parity tests
//! for PWR-1237 (bounded `ahead_behind` with and without commit-graph),
//! PWR-1242 (peeled all-tags `merge-base --independent`, combined diff
//! streaming), and PWR-1243 (O(log n) reftable delete/log-seek, streaming
//! tombstone scan, and >32 KiB log-only reftable tables).
use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, GraphLimits, Repository, StatusOptions, UntrackedMode,
    ref_format::{Format, RefQuery, RefSource},
    reftable::take_record_visits,
    store::{hotpath_counters, reset_hotpath_counters},
    write::{RefAction, RefCommand, RefEdit, RefExpectation, RefLog, Signature},
};
use std::{io::Write, path::Path, process::Stdio};

fn git_stdin(root: &Path, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
    let mut child = git_command(root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input)?;
    }
    let out = child.wait_with_output()?;
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn git_ahead_behind(root: &Path, left: &str, right: &str) -> Result<(usize, usize)> {
    let spec = format!("{left}...{right}");
    let out =
        String::from_utf8(git(root, &["rev-list", "--left-right", "--count", &spec])?.stdout)?;
    let mut parts = out.split_whitespace();
    let ahead = parts.next().ok_or("missing ahead")?.parse::<usize>()?;
    let behind = parts.next().ok_or("missing behind")?.parse::<usize>()?;
    Ok((ahead, behind))
}

#[test]
fn ahead_behind_stays_o1_across_n_2n_4n_with_and_without_commit_graph() -> Result {
    for n in [512usize, 1024, 2048] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main"])?;
        let mut stream = String::from("blob\nmark :1\ndata 4\nhi!\n");
        for i in 1..=n {
            let msg = format!("c{i}\n");
            stream.push_str(&format!(
                "commit refs/heads/origin-main\nmark :{}\ncommitter Test <t@e.invalid> {} +0000\ndata {}\n{msg}",
                i + 1,
                1_700_000_000 + i,
                msg.len()
            ));
            if i == 1 {
                stream.push_str("M 100644 :1 README\n");
            } else {
                stream.push_str(&format!("from :{i}\n"));
            }
        }
        // Create a local branch that is 3 ahead and 5 behind origin/main.
        let fork = n + 1 - 5;
        for j in 1..=3 {
            let msg = format!("local{j}\n");
            let parent = if j == 1 { fork } else { n + 1 + j - 1 };
            stream.push_str(&format!(
                "commit refs/heads/main\nmark :{}\ncommitter Test <t@e.invalid> {} +0000\ndata {}\n{msg}from :{parent}\n",
                n + 1 + j,
                1_700_100_000 + j,
                msg.len()
            ));
        }
        stream.push_str("done\n");
        git_stdin(root, &["fast-import", "--quiet"], stream.as_bytes())?;
        git(
            root,
            &[
                "update-ref",
                "refs/remotes/origin/main",
                "refs/heads/origin-main",
            ],
        )?;
        git(root, &["update-ref", "-d", "refs/heads/origin-main"])?;
        git(
            root,
            &["remote", "add", "origin", "https://example.invalid/r.git"],
        )?;
        git(root, &["config", "branch.main.remote", "origin"])?;
        git(root, &["config", "branch.main.merge", "refs/heads/main"])?;
        git(root, &["checkout", "-qf", "main"])?;
        git(root, &["repack", "-adq"])?;

        let expected = git_ahead_behind(root, "HEAD", "origin/main")?;
        assert_eq!(expected, (3, 5));

        // 1. Without commit-graph: bounded ODB walk inspects O(1) commits, not O(n).
        let repo = Repository::discover_history(root)?;
        reset_hotpath_counters();
        let status = repo.status_report(StatusOptions {
            branch: true,
            untracked: UntrackedMode::None,
            ..Default::default()
        })?;
        let work_no_cg = hotpath_counters();
        assert_eq!(status.branch.and_then(|b| b.ahead_behind), Some(expected));
        assert!(
            work_no_cg.odb_frontier_visits <= 32,
            "n={n} (no CG): expected O(1) odb_frontier_visits, got {work_no_cg:?}"
        );

        // 2. With commit-graph: generation-ordered paint visits O(1) rows, not O(n).
        git(root, &["commit-graph", "write", "--reachable"])?;
        let repo = Repository::discover_history(root)?;
        reset_hotpath_counters();
        let status = repo.status_report(StatusOptions {
            branch: true,
            untracked: UntrackedMode::None,
            ..Default::default()
        })?;
        let work_cg = hotpath_counters();
        assert_eq!(status.branch.and_then(|b| b.ahead_behind), Some(expected));
        assert!(
            work_cg.graph_visited_nodes <= 16 && work_cg.odb_frontier_visits == 0,
            "n={n} (with CG): expected O(1) graph_visited_nodes, got {work_cg:?}"
        );
    }
    Ok(())
}

#[test]
fn ahead_behind_matches_git_on_crisscross_clock_skew_octopus_disjoint_and_sha256() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;

        // Build base -> A, B; criss-cross M1(A,B) and M2(B,A) with clock skew,
        // an octopus merge, and a disjoint orphan branch.
        let mut stream = String::from("blob\nmark :1\ndata 2\nx\n");
        stream.push_str(
            "commit refs/heads/base\nmark :2\ncommitter T <t@e> 1700000100 +0000\ndata 4\nbase\nM 100644 :1 f\n",
        );
        // Intentional clock skew: children have older timestamps than base!
        stream.push_str(
            "commit refs/heads/a\nmark :3\ncommitter T <t@e> 1700000050 +0000\ndata 1\na\nfrom :2\n",
        );
        stream.push_str(
            "commit refs/heads/b\nmark :4\ncommitter T <t@e> 1700000040 +0000\ndata 1\nb\nfrom :2\n",
        );
        stream.push_str(
            "commit refs/heads/c\nmark :5\ncommitter T <t@e> 1700000030 +0000\ndata 1\nc\nfrom :2\n",
        );
        // Criss-cross merges
        stream.push_str(
            "commit refs/heads/cc1\nmark :6\ncommitter T <t@e> 1700000020 +0000\ndata 3\ncc1\nfrom :3\nmerge :4\n",
        );
        stream.push_str(
            "commit refs/heads/cc2\nmark :7\ncommitter T <t@e> 1700000010 +0000\ndata 3\ncc2\nfrom :4\nmerge :3\n",
        );
        // Extra commits on top of cc1 and cc2
        stream.push_str(
            "commit refs/heads/cc1\nmark :8\ncommitter T <t@e> 1700000200 +0000\ndata 4\ncc1b\nfrom :6\n",
        );
        // Octopus merge of a, b, c
        stream.push_str(
            "commit refs/heads/oct\nmark :9\ncommitter T <t@e> 1700000300 +0000\ndata 3\noct\nfrom :3\nmerge :4\nmerge :5\n",
        );
        // Disjoint root history
        stream.push_str(
            "commit refs/heads/orphan\nmark :10\ncommitter T <t@e> 1700000400 +0000\ndata 6\norphan\nM 100644 :1 o\n",
        );
        stream.push_str(
            "commit refs/heads/orphan\nmark :11\ncommitter T <t@e> 1700000401 +0000\ndata 7\norphan2\nfrom :10\n",
        );
        stream.push_str("done\n");
        git_stdin(root, &["fast-import", "--quiet"], stream.as_bytes())?;
        git(root, &["update-ref", "refs/heads/main", "refs/heads/cc1"])?;
        git(root, &["checkout", "-qf", "main"])?;
        git(
            root,
            &["remote", "add", "origin", "https://example.invalid/r.git"],
        )?;

        let pairs = [
            ("cc1", "cc1"),
            ("cc1", "cc2"),
            ("cc2", "cc1"),
            ("cc1", "base"),
            ("base", "cc1"),
            ("oct", "cc1"),
            ("cc1", "orphan"),
        ];
        for with_cg in [false, true] {
            if with_cg {
                git(root, &["commit-graph", "write", "--reachable"])?;
            }
            for (left, right) in pairs {
                let left_ref = format!("refs/heads/{left}");
                let right_ref = format!("refs/heads/{right}");
                git(root, &["update-ref", "refs/heads/main", &left_ref])?;
                git(
                    root,
                    &["update-ref", "refs/remotes/origin/main", &right_ref],
                )?;
                git(root, &["config", "branch.main.remote", "origin"])?;
                git(root, &["config", "branch.main.merge", "refs/heads/main"])?;
                let expected = git_ahead_behind(root, &left_ref, &right_ref)?;
                let repo = Repository::discover_history(root)?;
                let status = repo.status_report(StatusOptions {
                    branch: true,
                    untracked: UntrackedMode::None,
                    ..Default::default()
                })?;
                assert_eq!(
                    status.branch.and_then(|b| b.ahead_behind),
                    Some(expected),
                    "hash={hash} with_cg={with_cg} pair=({left}, {right})"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn reftable_delete_log_seek_tombstone_streaming_and_log_only_gc_tables() -> Result {
    let mut delete_visits = Vec::new();
    for n_refs in [1_000usize, 2_000, 4_000] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--ref-format=reftable"])?;
        git(root, &["commit", "--allow-empty", "-qm", "init"])?;
        let head = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
            .trim()
            .to_owned();
        let mut create = String::new();
        for i in 0..n_refs {
            create.push_str(&format!("create refs/heads/b_{i:05} {head}\n"));
        }
        git_stdin(root, &["update-ref", "--stdin"], create.as_bytes())?;
        git(root, &["pack-refs", "--all"])?;

        // 1. Single delete via LocalRepository must use O(log n) record visits
        //    instead of scanning all n ref + log records.
        let target = format!("refs/heads/b_{:05}", n_refs / 2).into_bytes();
        let repo = Repository::discover_history(root)?;
        let _ = take_record_visits();
        let log = RefLog {
            committer: Signature {
                name: b"Test".to_vec(),
                email: b"t@e.invalid".to_vec(),
                seconds: 1_700_000_000,
                offset_minutes: 0,
            },
            message: Vec::new(),
        };
        repo.edit_single_ref(
            RefCommand {
                edit: RefEdit {
                    name: target.clone(),
                    action: RefAction::Delete,
                    expected: RefExpectation::Any,
                },
                no_deref: false,
                symbolic: None,
                create_reflog: false,
            },
            &log,
        )?;
        let visits = take_record_visits();
        delete_visits.push(visits);
        assert!(
            visits <= 256,
            "n={n_refs}: reftable delete visited {visits} records (expected O(log n))"
        );
        // Verify both the ref and its reflog were removed (C Git parity).
        let show = git_command(root)
            .args(["show-ref", "--verify", std::str::from_utf8(&target)?])
            .output()?;
        assert!(!show.status.success(), "deleted ref still exists");
        let log_exists = git_command(root)
            .args(["reflog", "exists", std::str::from_utf8(&target)?])
            .output()?;
        assert!(!log_exists.status.success(), "deleted reflog still exists");

        // Deleting under `core.ignorecase = true` (Windows/macOS default) must
        // also stay O(log n) without scanning every ref for namespace aliases.
        git(root, &["config", "core.ignorecase", "true"])?;
        let fold_target = format!("refs/heads/b_{:05}", n_refs / 2 + 1).into_bytes();
        let repo = Repository::discover_history(root)?;
        let _ = take_record_visits();
        repo.edit_single_ref(
            RefCommand {
                edit: RefEdit {
                    name: fold_target,
                    action: RefAction::Delete,
                    expected: RefExpectation::Any,
                },
                no_deref: false,
                symbolic: None,
                create_reflog: false,
            },
            &log,
        )?;
        let fold_visits = take_record_visits();
        assert!(
            fold_visits <= 256,
            "n={n_refs}: ignorecase reftable delete visited {fold_visits} records (expected O(log n))"
        );
        git(root, &["config", "--unset", "core.ignorecase"])?;

        // 2. 90% tombstone scan parity via streaming merge.
        let mut deletes = String::new();
        for i in 0..n_refs {
            if i != n_refs / 2 && i != n_refs / 2 + 1 && i % 10 != 0 {
                deletes.push_str(&format!("delete refs/heads/b_{i:05}\n"));
            }
        }
        git_stdin(root, &["update-ref", "--stdin"], deletes.as_bytes())?;
        let expected = git(root, &["for-each-ref", "refs/heads/"])?.stdout;
        let repo = Repository::discover_history(root)?;
        let format = Format::parse("%(objectname) %(objecttype)\t%(refname)")?;
        let rows = repo.ref_rows(&RefQuery {
            source: RefSource::All,
            patterns: &[b"refs/heads/".to_vec()],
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
        })?;
        let mut actual = Vec::new();
        for row in rows.iter() {
            actual.extend_from_slice(row);
            actual.push(b'\n');
        }
        assert_eq!(actual, expected, "n={n_refs}: tombstone scan mismatch");
    }
    assert!(
        delete_visits[2] <= delete_visits[0] * 2 + 64,
        "reftable delete visits scaled linearly: {delete_visits:?}"
    );

    // 3. Log-only reftable (>32 KiB with logs == 0 && log_index != 0, created by `git gc`)
    //    must open, list, and delete cleanly without returning FormatError::Position.
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main", "--ref-format=reftable"])?;
    git(root, &["commit", "--allow-empty", "-qm", "init"])?;
    let head = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
        .trim()
        .to_owned();
    let create: String = (0..5_000)
        .map(|i| format!("create refs/heads/g_{i:05} {head}\n"))
        .collect();
    git_stdin(root, &["update-ref", "--stdin"], create.as_bytes())?;
    git(root, &["pack-refs", "--all"])?;
    git(root, &["gc", "-q"])?;
    let repo = Repository::discover_history(root)?;
    assert!(repo.reference_exists(b"refs/heads/g_02500")?);
    let log = RefLog {
        committer: Signature {
            name: b"Test".to_vec(),
            email: b"t@e.invalid".to_vec(),
            seconds: 1_700_000_000,
            offset_minutes: 0,
        },
        message: Vec::new(),
    };
    repo.edit_single_ref(
        RefCommand {
            edit: RefEdit {
                name: b"refs/heads/g_02500".to_vec(),
                action: RefAction::Delete,
                expected: RefExpectation::Any,
            },
            no_deref: false,
            symbolic: None,
            create_reflog: false,
        },
        &log,
    )?;
    assert!(!Repository::discover_history(root)?.reference_exists(b"refs/heads/g_02500")?);
    Ok(())
}

#[test]
fn all_tags_independent_skips_tag_object_reads_using_peeled_packed_refs() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "--bare", "-qb", "main"])?;
    let mut stream = String::from("blob\nmark :1\ndata 2\na\n");
    for i in 1..=200 {
        let msg = format!("c{i}\n");
        stream.push_str(&format!(
            "commit refs/heads/main\nmark :{}\ncommitter T <t@e> {} +0000\ndata {}\n{msg}",
            i + 1,
            1_700_000_000 + i,
            msg.len()
        ));
        if i == 1 {
            stream.push_str("M 100644 :1 f\n");
        } else {
            stream.push_str(&format!("from :{i}\n"));
        }
    }
    for i in 1..=200 {
        let msg = format!("release v{i}\n");
        stream.push_str(&format!(
            "tag v{i:04}\nfrom :{}\ntagger T <t@e> {} +0000\ndata {}\n{msg}",
            i + 1,
            1_700_010_000 + i,
            msg.len()
        ));
    }
    stream.push_str("done\n");
    git_stdin(root, &["fast-import", "--quiet"], stream.as_bytes())?;
    git(root, &["pack-refs", "--all"])?;
    git(root, &["repack", "-adq"])?;
    git(root, &["commit-graph", "write", "--reachable"])?;

    let tag_names: Vec<String> = (1..=200).map(|i| format!("refs/tags/v{i:04}")).collect();
    let mut git_args = vec!["merge-base", "--independent"];
    git_args.extend(tag_names.iter().map(String::as_str));
    let expected = git(root, &git_args)?.stdout;

    let rev_refs: Vec<&BStr> = tag_names.iter().map(|s| BStr::new(s.as_bytes())).collect();
    let repo = Repository::discover_history(root)?;
    reset_hotpath_counters();
    let independent = repo.independent_commits(&rev_refs, GraphLimits::default())?;
    let work = hotpath_counters();
    let actual: String = independent.iter().map(|id| format!("{id}\n")).collect();
    assert_eq!(actual.as_bytes(), expected);
    // Peeled tag OIDs from packed-refs avoid inflating all 200 tag objects!
    assert!(
        work.object_reads <= 4,
        "expected peeled packed-refs to skip tag object inflates, got {work:?}"
    );
    Ok(())
}
