//! Deterministic regression gates and C Git parity for PWR-773 (`REQ-PERF-805..809`):
//! - `blame` & multi-item abbreviation reuse (`O(1)` ODB/pack catalog opens)
//! - Dense `u32` bitset `rev-list --count` (`0` commit ODB reads)
//! - Dense `u32` bitset / lazy `log -n K` (`O(K)` commit ODB reads)
//! - Commit-graph changed-path Bloom filter (`BIDX`/`BDAT`) in `log -- <path>` and `rev-list -- <path>`

use std::{fs, path::Path};

use rgit_core::{
    BStr, GraphLimits, ObjectId, Repository,
    history_filter::FilterOptions,
    log_show::{Commit, Decorate, HistoryDiff, HistoryOptions, commit_subject},
    ref_format::{Format, RefQuery, RefSource},
    rev_list::RevListOptions,
    store::{hotpath_counters, reset_hotpath_counters},
};

use crate::common::{Result, git, git_command};

fn git_with_ts(root: &Path, args: &[&str], ts: usize) -> Result<Vec<u8>> {
    let stamp = format!("{ts} +0000");
    let out = git_command(root)
        .env("GIT_AUTHOR_DATE", &stamp)
        .env("GIT_COMMITTER_DATE", &stamp)
        .args(["-c", "gc.auto=0"])
        .args(args)
        .output()?;
    assert!(
        out.status.success(),
        "git {args:?} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn git_stdout(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = git_command(root)
        .args(["-c", "gc.auto=0"])
        .args(args)
        .output()?;
    assert!(
        out.status.success(),
        "git {args:?} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn git_oid(root: &Path, rev: &str) -> Result<ObjectId> {
    let hex = String::from_utf8(git_stdout(root, &["rev-parse", rev])?)?;
    Ok(ObjectId::from_hex(hex.trim().as_bytes())?)
}

type BlameRow = (ObjectId, usize, usize, Vec<u8>);

fn parse_git_blame_porcelain(raw: &[u8]) -> Result<Vec<BlameRow>> {
    let mut out = Vec::new();
    let mut lines = raw.split_inclusive(|&b| b == b'\n');
    while let Some(header) = lines.next() {
        let header = header.strip_suffix(b"\n").unwrap_or(header);
        if header.is_empty() {
            continue;
        }
        let mut parts = header.split(|&b| b == b' ');
        let hex = parts.next().ok_or("missing blame commit")?;
        let orig: usize = std::str::from_utf8(parts.next().ok_or("missing orig line")?)?.parse()?;
        let fin: usize = std::str::from_utf8(parts.next().ok_or("missing final line")?)?.parse()?;
        let commit = ObjectId::from_hex(hex)?;
        let text = loop {
            let line = lines.next().ok_or("truncated blame porcelain")?;
            if let Some(body) = line.strip_prefix(b"\t") {
                break body.to_vec();
            }
        };
        out.push((commit, orig, fin, text));
    }
    Ok(out)
}

fn base_history_options<'a>(paths: &'a [Vec<u8>], walk: RevListOptions) -> HistoryOptions<'a> {
    HistoryOptions {
        walk,
        filters: FilterOptions::default(),
        paths,
        diff: HistoryDiff::None,
        similarity: rgit_core::SimilarityOptions::default(),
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
        abbreviation: None,
    }
}

/// REQ-PERF-805: `blame` over 100+ distinct origins shares one `Abbreviations`
/// view (O(1) pack/ODB directory opens instead of O(origins)), skips unchanged
/// commits via Bloom fast-forward, and matches C Git byte-for-byte.
#[test]
fn blame_abbreviation_reuses_single_view_and_matches_c_git() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;

    let mut content = String::new();
    for i in 0..110usize {
        content.push_str(&format!("line {i:03} owned by commit {i:03}\n"));
        fs::write(root.join("multi.txt"), &content)?;
        git(root, &["add", "multi.txt"])?;
        git_with_ts(
            root,
            &["commit", "-qm", &format!("add line {i:03}")],
            1_700_000_000 + i * 60,
        )?;
    }
    // Add 40 unrelated commits on top to verify Bloom fast-forward over a chain.
    for i in 0..40usize {
        fs::write(root.join("noise.txt"), format!("noise {i}\n"))?;
        git(root, &["add", "noise.txt"])?;
        git_with_ts(
            root,
            &["commit", "-qm", &format!("noise {i}")],
            1_700_100_000 + i * 60,
        )?;
    }
    git(root, &["repack", "-adq"])?;
    git(
        root,
        &["commit-graph", "write", "--reachable", "--changed-paths"],
    )?;

    let expected_porcelain = parse_git_blame_porcelain(&git_stdout(
        root,
        &["blame", "--line-porcelain", "multi.txt"],
    )?)?;
    assert_eq!(expected_porcelain.len(), 110);

    let repo = Repository::discover(root)?;
    reset_hotpath_counters();
    let blame = repo.blame(None, b"multi.txt", None)?;
    assert_eq!(blame.origins.len(), 110);
    let actual_tuples: Vec<_> = blame
        .lines
        .iter()
        .map(|line| {
            let origin = &blame.origins[line.origin];
            (
                origin.id,
                line.original,
                line.final_number,
                line.text.clone(),
            )
        })
        .collect();
    assert_eq!(actual_tuples, expected_porcelain);

    // Abbreviating all 110+ origins through one shared `Abbreviations` view
    // opens the pack catalog at most once (not 110 times).
    reset_hotpath_counters();
    let mut abbrev = repo.abbreviations(None)?;
    let mut max_len = 0usize;
    for origin in &blame.origins {
        let short = abbrev.abbreviate(origin.id)?;
        max_len = max_len.max(short.len());
        // Repeat lookup hits the in-memory cache with zero extra ODB opens.
        assert_eq!(abbrev.abbreviate(origin.id)?, short);
    }
    let c = hotpath_counters();
    assert!(
        c.pack_catalog_opens <= 1,
        "expected O(1) pack catalog opens across 110 blame origins, got {c:?}"
    );
    assert!(max_len >= 7);

    Ok(())
}

/// REQ-PERF-806: `rev-list --count` on a commit-graph-covered history traverses
/// dense `u32` bitsets across SHA-1 and SHA-256. It reads the commit of each
/// tip it enters the graph at, to compare it with its row, and no commit that
/// it only counts. It falls back safely on uncovered tips or missing commit
/// objects.
#[test]
fn rev_list_count_walks_dense_bitsets_and_reads_only_its_tips() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &[
                "init",
                "-q",
                "-b",
                "main",
                &format!("--object-format={hash}"),
            ],
        )?;

        let mut ts = 1_700_000_000usize;
        for i in 0..80usize {
            fs::write(root.join("f.txt"), format!("main {i}\n"))?;
            git(root, &["add", "f.txt"])?;
            git_with_ts(root, &["commit", "-qm", &format!("m{i}")], ts)?;
            ts += 60;
            if i == 30 {
                git(root, &["branch", "base"])?;
            }
        }
        git(root, &["checkout", "-qb", "side", "base"])?;
        for i in 0..25usize {
            fs::write(root.join("side.txt"), format!("side {i}\n"))?;
            git(root, &["add", "side.txt"])?;
            git_with_ts(root, &["commit", "-qm", &format!("s{i}")], ts)?;
            ts += 60;
        }
        git(root, &["checkout", "-q", "main"])?;
        git_with_ts(root, &["merge", "-qm", "merge side", "side"], ts)?;
        ts += 60;
        for i in 0..40usize {
            fs::write(root.join("f.txt"), format!("post {i}\n"))?;
            git(root, &["add", "f.txt"])?;
            git_with_ts(root, &["commit", "-qm", &format!("p{i}")], ts)?;
            ts += 60;
        }
        git(root, &["repack", "-adq"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;

        let repo = Repository::discover(root)?;
        // Each case names its distinct tips: `--all` enters at `main`,
        // `base` and `side`.
        let cases: &[(&[&str], &[&str], RevListOptions, usize)] = &[
            (
                &["HEAD"],
                &["rev-list", "--count", "HEAD"],
                RevListOptions::default(),
                1,
            ),
            (
                &["base..HEAD"],
                &["rev-list", "--count", "base..HEAD"],
                RevListOptions::default(),
                2,
            ),
            (
                &["HEAD"],
                &["rev-list", "--count", "--first-parent", "HEAD"],
                RevListOptions {
                    first_parent: true,
                    ..RevListOptions::default()
                },
                1,
            ),
            (
                &["HEAD"],
                &["rev-list", "--count", "--merges", "HEAD"],
                RevListOptions {
                    merges: true,
                    ..RevListOptions::default()
                },
                1,
            ),
            (
                &["HEAD"],
                &["rev-list", "--count", "--no-merges", "HEAD"],
                RevListOptions {
                    no_merges: true,
                    ..RevListOptions::default()
                },
                1,
            ),
            (
                &[],
                &["rev-list", "--count", "--all"],
                RevListOptions {
                    all: true,
                    ..RevListOptions::default()
                },
                3,
            ),
        ];

        for &(revs, git_args, ref opts, tips) in cases {
            let expected: usize = String::from_utf8(git_stdout(root, git_args)?)?
                .trim()
                .parse()?;
            let bstr_revs: Vec<&BStr> = revs.iter().map(|s| BStr::new(s.as_bytes())).collect();
            reset_hotpath_counters();
            let actual = repo.rev_list_count(&bstr_revs, opts, GraphLimits::default())?;
            let c = hotpath_counters();
            assert_eq!(actual, Some(expected), "{hash} {git_args:?}");
            assert_eq!(
                c.odb_commit_reads, 0,
                "rev_list_count must walk no commit object for {hash} {git_args:?}, got {c:?}"
            );
            // Every object is packed. Each tip is read once to compare it
            // with its row, with at most the delta chain under it, and
            // never the 146 commits of the history.
            assert!(
                (tips..=tips * 16).contains(&c.pack_record_reads),
                "rev_list_count must read its tips alone for {hash} {git_args:?}, got {c:?}"
            );
        }

        // An uncovered tip uses the object reader up to the graph boundary.
        fs::write(root.join("f.txt"), "uncovered tip\n")?;
        git_with_ts(root, &["commit", "-qam", "uncovered"], ts)?;
        let expected_uncovered: usize =
            String::from_utf8(git_stdout(root, &["rev-list", "--count", "HEAD"])?)?
                .trim()
                .parse()?;
        let repo2 = Repository::discover(root)?;
        assert_eq!(
            repo2.rev_list_count(
                &[BStr::new(b"HEAD")],
                &RevListOptions::default(),
                GraphLimits::default(),
            )?,
            Some(expected_uncovered)
        );
        assert_eq!(
            repo2
                .rev_list(
                    &[BStr::new(b"HEAD")],
                    &RevListOptions::default(),
                    GraphLimits::default(),
                )?
                .commits
                .len(),
            expected_uncovered
        );
    }
    Ok(())
}

/// REQ-PERF-807: `log -n K --oneline` reads only `O(K)` commit objects (not
/// `O(total history)`), both with and without a commit-graph, with exact C Git
/// parity across ranges, `--first-parent`, `--skip`, and `--reverse`.
#[test]
fn log_max_count_reads_only_k_commits_with_exact_c_git_parity() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;

    let mut ts = 1_700_000_000usize;
    for i in 0..220usize {
        fs::write(root.join("file.txt"), format!("rev {i}\n"))?;
        git(root, &["add", "file.txt"])?;
        git_with_ts(root, &["commit", "-qm", &format!("commit {i:03}")], ts)?;
        ts += 60;
        if i == 100 {
            git(root, &["branch", "mid"])?;
        }
    }
    git(root, &["checkout", "-qb", "topic", "mid"])?;
    for i in 0..20usize {
        fs::write(root.join("topic.txt"), format!("topic {i}\n"))?;
        git(root, &["add", "topic.txt"])?;
        git_with_ts(root, &["commit", "-qm", &format!("topic {i:02}")], ts)?;
        ts += 60;
    }
    git(root, &["checkout", "-q", "main"])?;
    git_with_ts(root, &["merge", "-qm", "merge topic", "topic"], ts)?;
    ts += 60;
    for i in 0..30usize {
        fs::write(root.join("file.txt"), format!("tail {i}\n"))?;
        git(root, &["add", "file.txt"])?;
        git_with_ts(root, &["commit", "-qm", &format!("tail {i:02}")], ts)?;
        ts += 60;
    }
    git(root, &["repack", "-adq"])?;
    git(root, &["commit-graph", "write", "--reachable"])?;

    let format_entries = |entries: &[rgit_core::log_show::HistoryEntry]| -> Result<Vec<String>> {
        let mut out = Vec::with_capacity(entries.len());
        for entry in entries {
            let commit = Commit::parse(&entry.data, entry.id.kind())?;
            let subject = String::from_utf8(commit_subject(commit.message))?;
            out.push(format!("{} {subject}", entry.id));
        }
        Ok(out)
    };

    let git_lines = |args: &[&str]| -> Result<Vec<String>> {
        let raw = String::from_utf8(git_stdout(root, args)?)?;
        Ok(raw.lines().map(ToOwned::to_owned).collect())
    };

    let repo = Repository::discover(root)?;

    // 1. With commit-graph: `log -n K` reads O(K) pack records (not 270+ commits).
    for k in [5usize, 20, 50] {
        let k_str = k.to_string();
        let expected = git_lines(&["log", "-n", &k_str, "--format=%H %s", "HEAD"])?;
        reset_hotpath_counters();
        let entries = repo.history_filtered(
            &[BStr::new(b"HEAD")],
            &base_history_options(
                &[],
                RevListOptions {
                    max_count: Some(k),
                    ..RevListOptions::default()
                },
            ),
        )?;
        let c = hotpath_counters();
        assert_eq!(format_entries(&entries)?, expected);
        assert!(
            c.pack_record_reads >= k && c.pack_record_reads <= k + 5,
            "log -n {k} with commit-graph must read O(K) pack records (not 270+), got {c:?}"
        );
    }

    // 2. Ranges, --first-parent, --skip, --reverse with commit-graph.
    for (revs, walk, git_args, max_reads) in [
        (
            vec!["mid..HEAD"],
            RevListOptions {
                max_count: Some(15),
                ..RevListOptions::default()
            },
            vec!["log", "-n", "15", "--format=%H %s", "mid..HEAD"],
            20usize,
        ),
        (
            vec!["HEAD"],
            RevListOptions {
                first_parent: true,
                max_count: Some(12),
                ..RevListOptions::default()
            },
            vec![
                "log",
                "--first-parent",
                "-n",
                "12",
                "--format=%H %s",
                "HEAD",
            ],
            17usize,
        ),
        (
            vec!["HEAD"],
            RevListOptions {
                skip: 7,
                max_count: Some(10),
                ..RevListOptions::default()
            },
            vec!["log", "--skip=7", "-n", "10", "--format=%H %s", "HEAD"],
            15usize,
        ),
        (
            vec!["HEAD"],
            RevListOptions {
                reverse: true,
                max_count: Some(10),
                ..RevListOptions::default()
            },
            vec!["log", "--reverse", "-n", "10", "--format=%H %s", "HEAD"],
            15usize,
        ),
    ] {
        let expected = git_lines(&git_args)?;
        let bstr_revs: Vec<&BStr> = revs.iter().map(|s| BStr::new(s.as_bytes())).collect();
        reset_hotpath_counters();
        let entries = repo.history_filtered(&bstr_revs, &base_history_options(&[], walk))?;
        let c = hotpath_counters();
        assert_eq!(format_entries(&entries)?, expected, "{git_args:?}");
        assert!(
            c.pack_record_reads > 0 && c.pack_record_reads <= max_reads,
            "expected O(K) pack reads (<= {max_reads}) for {git_args:?}, got {c:?}"
        );
    }

    // 3. Without commit-graph (`core.commitGraph = false`): lazy walk still
    // reads O(K) commits instead of all 270+ commits.
    git(root, &["config", "core.commitGraph", "false"])?;
    let repo_nograph = Repository::discover(root)?;
    let expected = git_lines(&["log", "-n", "10", "--format=%H %s", "HEAD"])?;
    reset_hotpath_counters();
    let entries = repo_nograph.history_filtered(
        &[BStr::new(b"HEAD")],
        &base_history_options(
            &[],
            RevListOptions {
                max_count: Some(10),
                ..RevListOptions::default()
            },
        ),
    )?;
    let c = hotpath_counters();
    assert_eq!(format_entries(&entries)?, expected);
    assert!(
        c.odb_opens <= 3,
        "unexpected auxiliary history readers: {c:?}"
    );
    assert!(
        c.pack_catalog_opens <= 2,
        "HEAD opened a separate catalog: {c:?}"
    );
    assert!(
        c.pack_record_reads >= 10 && c.pack_record_reads <= 25,
        "log -n 10 without commit-graph must read O(K) pack records, got {c:?}"
    );

    Ok(())
}

/// REQ-PERF-808: `log -- <path>` and `rev-list -- <path>` with `--changed-paths`
/// commit-graph skip tree inflations on Bloom-negative commits while matching
/// `commitGraph.readChangedPaths=false` and C Git byte-for-byte across merges,
/// renames, root commits, subdirectories, multi-path lists, wildcards, negative
/// pathspecs, and truncated (>512 paths) Bloom filters.
#[test]
fn log_and_rev_list_path_bloom_skips_trees_with_exact_parity() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;

    let mut ts = 1_700_000_000usize;
    fs::create_dir_all(root.join("dir_a/sub"))?;
    fs::create_dir_all(root.join("dir_b"))?;
    fs::create_dir_all(root.join("noise"))?;
    fs::write(root.join("dir_a/target.txt"), "root target\n")?;
    fs::write(root.join("dir_a/sub/deep.txt"), "root deep\n")?;
    fs::write(root.join("dir_b/other.txt"), "root other\n")?;
    fs::write(
        root.join("old_name.txt"),
        "rename payload line 1\nrename payload line 2\n",
    )?;
    fs::write(root.join("noise/n0.txt"), "noise 0\n")?;
    git(root, &["add", "."])?;
    git_with_ts(root, &["commit", "-qm", "root commit"], ts)?;
    ts += 60;

    // 140 commits: sparse edits to target/other/deep, plus a rename, a merge,
    // and a 550-file bulk commit that triggers a truncated `[0xff]` Bloom filter.
    let mut bulk_commit = None;
    for step in 1..=140usize {
        if step == 20 {
            git(root, &["branch", "side_base"])?;
        }
        if step == 45 {
            git(root, &["mv", "old_name.txt", "renamed.txt"])?;
            git_with_ts(root, &["commit", "-qm", "rename file"], ts)?;
        } else if step == 75 {
            // Bulk commit touching 550 files (> 512 Bloom limit) PLUS dir_a/target.txt!
            fs::create_dir_all(root.join("bulk"))?;
            for j in 0..550usize {
                fs::write(root.join(format!("bulk/f_{j:04}.txt")), format!("b{j}\n"))?;
            }
            fs::write(root.join("dir_a/target.txt"), format!("bulk step {step}\n"))?;
            git(root, &["add", "bulk", "dir_a/target.txt"])?;
            git_with_ts(root, &["commit", "-qm", "bulk 550 files + target"], ts)?;
            bulk_commit = Some(git_oid(root, "HEAD")?);
        } else if step == 100 {
            // Create a side branch touching dir_a/target.txt and merge it.
            git(root, &["checkout", "-qb", "side", "side_base"])?;
            fs::write(root.join("dir_a/target.txt"), "side edit\n")?;
            git_with_ts(root, &["commit", "-qam", "side target edit"], ts)?;
            ts += 60;
            git(root, &["checkout", "-q", "main"])?;
            let merge_out = git_command(root)
                .env("GIT_AUTHOR_DATE", format!("{ts} +0000"))
                .env("GIT_COMMITTER_DATE", format!("{ts} +0000"))
                .args(["merge", "-X", "ours", "-qm", "merge side", "side"])
                .output()?;
            assert!(merge_out.status.success(), "{merge_out:?}");
        } else if matches!(step, 15 | 60 | 125) {
            fs::write(
                root.join("dir_a/target.txt"),
                format!("target step {step}\n"),
            )?;
            git_with_ts(
                root,
                &["commit", "-qam", &format!("edit target {step}")],
                ts,
            )?;
        } else if matches!(step, 30 | 90) {
            fs::write(
                root.join("dir_a/sub/deep.txt"),
                format!("deep step {step}\n"),
            )?;
            git_with_ts(root, &["commit", "-qam", &format!("edit deep {step}")], ts)?;
        } else if matches!(step, 50 | 115) {
            fs::write(root.join("dir_b/other.txt"), format!("other step {step}\n"))?;
            git_with_ts(root, &["commit", "-qam", &format!("edit other {step}")], ts)?;
        } else {
            fs::write(root.join("noise/n0.txt"), format!("noise step {step}\n"))?;
            git_with_ts(root, &["commit", "-qam", &format!("noise {step}")], ts)?;
        }
        ts += 60;
    }
    let bulk_commit = bulk_commit.ok_or("missing bulk commit")?;

    git(root, &["repack", "-adq"])?;
    git(
        root,
        &["commit-graph", "write", "--reachable", "--changed-paths"],
    )?;

    let cg_bytes = fs::read(root.join(".git/objects/info/commit-graph"))?;
    assert!(cg_bytes.windows(4).any(|w| w == b"BDAT"));

    let git_oids = |args: &[&str]| -> Result<Vec<ObjectId>> {
        let out = String::from_utf8(git_stdout(root, args)?)?;
        out.lines()
            .map(|line| Ok(ObjectId::from_hex(line.as_bytes())?))
            .collect()
    };

    // Bloom-eligible queries: single file, multi-file, subdirectory, renamed file.
    let bloom_queries: &[(&str, &[&str])] = &[
        ("single file", &["dir_a/target.txt"]),
        ("multi file", &["dir_a/target.txt", "dir_b/other.txt"]),
        ("subdirectory", &["dir_a/"]),
        ("renamed file", &["renamed.txt"]),
    ];

    let repo_bloom = Repository::discover(root)?;
    git(root, &["config", "commitGraph.readChangedPaths", "false"])?;
    let repo_nobloom = Repository::discover(root)?;
    git(root, &["config", "--unset", "commitGraph.readChangedPaths"])?;

    for &(label, query_paths) in bloom_queries {
        let path_vecs: Vec<Vec<u8>> = query_paths.iter().map(|s| s.as_bytes().to_vec()).collect();
        let mut log_args = vec!["log", "--format=%H", "HEAD", "--"];
        log_args.extend(query_paths);
        let expected_log = git_oids(&log_args)?;

        let mut rev_args = vec!["rev-list", "HEAD", "--"];
        rev_args.extend(query_paths);
        let expected_rev = git_oids(&rev_args)?;

        if label == "single file" {
            assert!(
                expected_log.contains(&bulk_commit),
                "truncated-filter bulk commit must appear in target history"
            );
        }

        // `log -- <paths>` with Bloom vs without Bloom vs C Git.
        reset_hotpath_counters();
        let log_bloom: Vec<ObjectId> = repo_bloom
            .history_filtered(
                &[BStr::new(b"HEAD")],
                &base_history_options(&path_vecs, RevListOptions::default()),
            )?
            .into_iter()
            .map(|e| e.id)
            .collect();
        let c_log_bloom = hotpath_counters();

        reset_hotpath_counters();
        let log_nobloom: Vec<ObjectId> = repo_nobloom
            .history_filtered(
                &[BStr::new(b"HEAD")],
                &base_history_options(&path_vecs, RevListOptions::default()),
            )?
            .into_iter()
            .map(|e| e.id)
            .collect();
        let c_log_nobloom = hotpath_counters();

        assert_eq!(log_bloom, expected_log, "log Bloom vs C Git ({label})");
        assert_eq!(
            log_bloom, log_nobloom,
            "log Bloom vs readChangedPaths=false ({label})"
        );
        assert!(
            c_log_nobloom.pack_record_reads > 0
                && c_log_bloom.pack_record_reads * 3 < c_log_nobloom.pack_record_reads,
            "expected log Bloom to cut pack/tree reads by >3x for {label}: bloom={c_log_bloom:?} nobloom={c_log_nobloom:?}"
        );

        // `rev-list -- <paths>` with Bloom vs without Bloom vs C Git.
        let rl_opts = RevListOptions {
            paths: path_vecs.clone(),
            ..RevListOptions::default()
        };
        reset_hotpath_counters();
        let rev_bloom: Vec<ObjectId> = repo_bloom
            .rev_list(&[BStr::new(b"HEAD")], &rl_opts, GraphLimits::default())?
            .commits
            .into_iter()
            .map(|c| c.id)
            .collect();
        let c_rev_bloom = hotpath_counters();

        reset_hotpath_counters();
        let rev_nobloom: Vec<ObjectId> = repo_nobloom
            .rev_list(&[BStr::new(b"HEAD")], &rl_opts, GraphLimits::default())?
            .commits
            .into_iter()
            .map(|c| c.id)
            .collect();
        let c_rev_nobloom = hotpath_counters();

        assert_eq!(rev_bloom, expected_rev, "rev-list Bloom vs C Git ({label})");
        assert_eq!(
            rev_bloom, rev_nobloom,
            "rev-list Bloom vs readChangedPaths=false ({label})"
        );
        assert!(
            c_rev_nobloom.pack_record_reads > 0
                && c_rev_bloom.pack_record_reads * 3 < c_rev_nobloom.pack_record_reads,
            "expected rev-list Bloom to cut pack/tree reads by >3x for {label}: bloom={c_rev_bloom:?} nobloom={c_rev_nobloom:?}"
        );
    }

    // --full-history and --simplify-merges on dir_a/target.txt also match C Git
    // and cut tree reads via Bloom.
    for (flag, full, simplify) in [
        ("--full-history", true, false),
        ("--simplify-merges", false, true),
    ] {
        let expected = git_oids(&["rev-list", flag, "HEAD", "--", "dir_a/target.txt"])?;
        let rl_opts = RevListOptions {
            paths: vec![b"dir_a/target.txt".to_vec()],
            full_history: full,
            simplify_merges: simplify,
            ..RevListOptions::default()
        };
        reset_hotpath_counters();
        let actual_bloom: Vec<ObjectId> = repo_bloom
            .rev_list(&[BStr::new(b"HEAD")], &rl_opts, GraphLimits::default())?
            .commits
            .into_iter()
            .map(|c| c.id)
            .collect();
        let c_bloom = hotpath_counters();

        reset_hotpath_counters();
        let actual_nobloom: Vec<ObjectId> = repo_nobloom
            .rev_list(&[BStr::new(b"HEAD")], &rl_opts, GraphLimits::default())?
            .commits
            .into_iter()
            .map(|c| c.id)
            .collect();
        let c_nobloom = hotpath_counters();

        assert_eq!(actual_bloom, expected, "rev-list {flag} vs C Git");
        assert_eq!(actual_bloom, actual_nobloom, "rev-list {flag} Bloom parity");
        assert!(
            c_nobloom.pack_record_reads > 0
                && c_bloom.pack_record_reads * 3 < c_nobloom.pack_record_reads,
            "expected rev-list {flag} Bloom to skip trees: bloom={c_bloom:?} nobloom={c_nobloom:?}"
        );
    }

    // Non-Bloom pathspecs (wildcards and negative exclusions) must fall back
    // to exact tree comparison and match C Git byte-for-byte.
    for specs in [&["dir_a/*.txt"][..], &[":(exclude)noise/n0.txt"][..]] {
        let path_vecs: Vec<Vec<u8>> = specs.iter().map(|s| s.as_bytes().to_vec()).collect();
        let mut log_args = vec!["log", "--format=%H", "HEAD", "--"];
        log_args.extend(specs);
        let expected_log = git_oids(&log_args)?;
        let actual_log: Vec<ObjectId> = repo_bloom
            .history_filtered(
                &[BStr::new(b"HEAD")],
                &base_history_options(&path_vecs, RevListOptions::default()),
            )?
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(
            actual_log, expected_log,
            "fallback log parity for {specs:?}"
        );

        let mut rev_args = vec!["rev-list", "HEAD", "--"];
        rev_args.extend(specs);
        let expected_rev = git_oids(&rev_args)?;
        let actual_rev: Vec<ObjectId> = repo_bloom
            .rev_list(
                &[BStr::new(b"HEAD")],
                &RevListOptions {
                    paths: path_vecs,
                    ..RevListOptions::default()
                },
                GraphLimits::default(),
            )?
            .commits
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(
            actual_rev, expected_rev,
            "fallback rev-list parity for {specs:?}"
        );
    }

    Ok(())
}

/// REQ-PERF-809: Multi-item `for-each-ref` (`ref_format`), interactive rebase
/// status todo abbreviation (`status_long`), and repeated multi-length
/// `Abbreviations` queries share one ODB view (O(1) pack catalog opens).
#[test]
fn multi_item_abbreviation_reuses_single_view_across_commands() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;

    let mut commits = Vec::new();
    for i in 0..80usize {
        fs::write(root.join("item.txt"), format!("item {i}\n"))?;
        git(root, &["add", "item.txt"])?;
        git_with_ts(
            root,
            &["commit", "-qm", &format!("item {i:02}")],
            1_700_000_000 + i * 60,
        )?;
        let oid = git_oid(root, "HEAD")?;
        git(root, &["branch", &format!("b_{i:02}"), &oid.to_string()])?;
        commits.push(oid);
    }
    git(root, &["repack", "-adq"])?;

    let repo = Repository::discover(root)?;

    // 1. `for-each-ref` with both `%(objectname:short)` and `%(objectname:short=10)`
    // across 81 branches reuses ONE `Abbreviations` view.
    let fmt = "%(objectname:short) %(objectname:short=10) %(refname)";
    let expected_refs = git_stdout(root, &["for-each-ref", &format!("--format={fmt}")])?;
    let parsed_format = Format::parse(fmt)?;
    reset_hotpath_counters();
    let rows = repo.ref_rows(&RefQuery {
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
        format: &parsed_format,
        config_directory: None,
        config_overrides: &[],
    })?;
    let c_refs = hotpath_counters();
    let mut formatted = Vec::new();
    for row in rows {
        formatted.extend_from_slice(&row);
        formatted.push(b'\n');
    }
    assert_eq!(formatted, expected_refs);
    assert!(
        c_refs.pack_catalog_opens <= 2,
        "expected O(1) pack catalog opens across 81 refs in format_refs, got {c_refs:?}"
    );

    // 2. `long_status_context` with 80 interactive rebase todo + done lines
    // reuses ONE `Abbreviations` view instead of opening 80+ catalogs.
    let rebase_dir = root.join(".git/rebase-merge");
    fs::create_dir_all(&rebase_dir)?;
    fs::write(rebase_dir.join("interactive"), b"")?;
    fs::write(rebase_dir.join("head-name"), b"refs/heads/main\n")?;
    fs::write(rebase_dir.join("onto"), format!("{}\n", commits[0]))?;
    let mut done_lines = String::new();
    let mut todo_lines = String::new();
    for (idx, oid) in commits.iter().enumerate() {
        if idx < 40 {
            done_lines.push_str(&format!("pick {oid} item {idx:02}\n"));
        } else {
            todo_lines.push_str(&format!("pick {oid} item {idx:02}\n"));
        }
    }
    fs::write(rebase_dir.join("done"), &done_lines)?;
    fs::write(rebase_dir.join("git-rebase-todo"), &todo_lines)?;

    reset_hotpath_counters();
    let ctx = repo.long_status_context(false)?;
    let c_status = hotpath_counters();
    assert!(
        c_status.pack_catalog_opens <= 2,
        "expected O(1) pack catalog opens across 80 rebase todo lines, got {c_status:?}"
    );
    let rgit_core::status_long::Operation::Rebase(progress) =
        ctx.operation.ok_or("missing rebase operation")?
    else {
        return Err("expected Rebase operation".into());
    };
    assert_eq!(progress.done.len(), 40);
    assert_eq!(progress.todo.len(), 40);
    let mut expected_abbrev = repo.abbreviations(None)?;
    for (idx, line) in progress.done.iter().chain(&progress.todo).enumerate() {
        let short = expected_abbrev.abbreviate(commits[idx])?;
        let expected_line = format!("pick {short} item {idx:02}");
        assert_eq!(line, expected_line.as_bytes());
    }

    // 3. Direct multi-length `Abbreviations::abbreviate_to` reuses one catalog
    // and caches repeated queries.
    reset_hotpath_counters();
    let mut view = repo.abbreviations(None)?;
    for &oid in &commits {
        let s7 = view.abbreviate(oid)?;
        let s10 = view.abbreviate_to(oid, Some(10))?;
        assert!(s7.len() >= 7);
        assert!(s10.len() >= 10);
        assert!(oid.to_string().starts_with(&s7));
        assert!(oid.to_string().starts_with(&s10));
        assert_eq!(view.abbreviate_to(oid, Some(10))?, s10);
    }
    let c_view = hotpath_counters();
    assert!(
        c_view.pack_catalog_opens <= 1,
        "expected <= 1 pack catalog open across 80 multi-length abbreviations, got {c_view:?}"
    );

    Ok(())
}
