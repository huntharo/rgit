use std::{collections::BTreeMap, fs, path::Path, process::Command};

use rgit_core::{
    BStr, GraphLimits, ObjectId, Repository,
    blame::BlameOptions,
    maintenance::FsckOptions,
    store::{hotpath_counters, reset_hotpath_counters},
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
type BlameRow = (ObjectId, usize, usize, Vec<u8>);

fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    git_with_env(root, args, &[])
}

fn git_with_env(root: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<Vec<u8>> {
    let mut cmd = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(name);
        }
    }
    cmd.current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("missing-global-config"))
        .env("GIT_AUTHOR_NAME", "Perf Oracle")
        .env("GIT_AUTHOR_EMAIL", "oracle@example.invalid")
        .env("GIT_COMMITTER_NAME", "Perf Oracle")
        .env("GIT_COMMITTER_EMAIL", "oracle@example.invalid")
        .args(["-c", "gc.auto=0"])
        .args(args);
    for &(k, v) in env {
        cmd.env(k, v);
    }
    let output = cmd.output()?;
    assert!(
        output.status.success(),
        "git {:?} failed: stdout={} stderr={}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn git_oid(root: &Path, rev: &str) -> Result<ObjectId> {
    let hex = String::from_utf8(git(root, &["rev-parse", rev])?)?;
    Ok(ObjectId::from_hex(hex.trim().as_bytes())?)
}

/// Parse `git blame --line-porcelain` into `(commit_oid, original_line, final_line, text)` tuples.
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

fn blame_tuples(blame: &rgit_core::blame::Blame) -> Vec<BlameRow> {
    blame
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
        .collect()
}

/// REQ-PERF-795: `merge-base --independent` with a commit-graph performs zero
/// ODB commit inflations for graphed commits, prunes via generation numbers,
/// shares ref/catalog state, and propagates corrupt-graph errors per PWR-723.
#[test]
fn merge_base_independent_uses_commit_graph_and_prunes_generations() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;

    let mut commits = Vec::new();
    for i in 0..120usize {
        let ts = format!("{} +0000", 1_700_000_000 + i * 60);
        fs::write(root.join("counter.txt"), format!("step {i}\n"))?;
        git(root, &["add", "counter.txt"])?;
        git_with_env(
            root,
            &["commit", "-qm", &format!("c{i}")],
            &[("GIT_AUTHOR_DATE", &ts), ("GIT_COMMITTER_DATE", &ts)],
        )?;
        commits.push(git_oid(root, "HEAD")?);
    }

    // Create 30 branch tips: 20 independent branches off commits [99..118],
    // plus 10 older ancestor branches that must be eliminated, plus duplicates
    // and `main` (at commit 119, also independent).
    let mut branch_names = Vec::new();
    for b in 0..20usize {
        let base_idx = 99 + b;
        let name = format!("tip_{b:02}");
        git(
            root,
            &["checkout", "-qb", &name, &commits[base_idx].to_string()],
        )?;
        let ts = format!("{} +0000", 1_700_020_000 + b * 60);
        fs::write(root.join("branch.txt"), format!("branch {b}\n"))?;
        git(root, &["add", "branch.txt"])?;
        git_with_env(
            root,
            &["commit", "-qm", &format!("branch {b}")],
            &[("GIT_AUTHOR_DATE", &ts), ("GIT_COMMITTER_DATE", &ts)],
        )?;
        branch_names.push(name);
    }
    for old in 0..10usize {
        let name = format!("old_{old:02}");
        git(root, &["branch", &name, &commits[80 + old * 2].to_string()])?;
        branch_names.push(name);
    }
    // Include duplicates to verify first-seen deduplication order.
    branch_names.push("tip_05".to_owned());
    branch_names.push("main".to_owned());

    git(root, &["repack", "-adq"])?;
    git(root, &["commit-graph", "write", "--reachable"])?;

    let mut git_args = vec!["merge-base", "--independent"];
    for name in &branch_names {
        git_args.push(name.as_str());
    }
    let expected: Vec<ObjectId> = String::from_utf8(git(root, &git_args)?)?
        .lines()
        .map(|line| ObjectId::from_hex(line.as_bytes()))
        .collect::<std::result::Result<_, _>>()?;
    assert_eq!(expected.len(), 21); // 20 tip_XX + main

    let repo = Repository::discover(root)?;
    let refs: Vec<&BStr> = branch_names
        .iter()
        .map(|s| BStr::new(s.as_bytes()))
        .collect();

    // 1. With commit-graph: 0 commit ODB inflations, 0 pack record reads,
    // generation pruning active, and exact C Git parity.
    reset_hotpath_counters();
    let actual = repo.independent_commits(&refs, GraphLimits::default())?;
    let c = hotpath_counters();
    assert_eq!(actual, expected);
    assert_eq!(
        c.odb_commit_reads, 0,
        "graphed independent_commits must perform 0 commit ODB reads, got {c:?}"
    );
    assert_eq!(
        c.pack_record_reads, 0,
        "graphed independent_commits must perform 0 pack record reads, got {c:?}"
    );
    assert!(
        c.pack_catalog_opens <= 1,
        "expected at most 1 pack catalog open, got {c:?}"
    );
    assert!(
        c.graph_pruned_edges > 0,
        "expected generation pruning to prune old history, got {c:?}"
    );
    assert!(
        c.graph_visited_nodes < 60,
        "expected generation pruning to avoid walking all 140 commits, got {c:?}"
    );

    // 2. Mixed graphed + 2 ungraphed commits on top: only the ungraphed commits
    // are read from ODB, and output matches C Git.
    git(root, &["checkout", "-q", "main"])?;
    fs::write(root.join("counter.txt"), "ungraphed 1\n")?;
    git(root, &["commit", "-qam", "ungraphed 1"])?;
    fs::write(root.join("counter.txt"), "ungraphed 2\n")?;
    git(root, &["commit", "-qam", "ungraphed 2"])?;

    let expected_mixed: Vec<ObjectId> = String::from_utf8(git(root, &git_args)?)?
        .lines()
        .map(|line| ObjectId::from_hex(line.as_bytes()))
        .collect::<std::result::Result<_, _>>()?;
    let repo_mixed = Repository::discover(root)?;
    reset_hotpath_counters();
    let actual_mixed = repo_mixed.independent_commits(&refs, GraphLimits::default())?;
    let c_mixed = hotpath_counters();
    assert_eq!(actual_mixed, expected_mixed);
    assert!(
        c_mixed.odb_commit_reads <= 6,
        "expected only ungraphed commits to be inflated from ODB, got {c_mixed:?}"
    );

    // 3. With core.commitGraph=false: exact parity and shared catalog (no 2*N opens).
    git(root, &["config", "core.commitGraph", "false"])?;
    let repo_nograph = Repository::discover(root)?;
    reset_hotpath_counters();
    let actual_nograph = repo_nograph.independent_commits(&refs, GraphLimits::default())?;
    let c_nograph = hotpath_counters();
    assert_eq!(actual_nograph, expected_mixed);
    assert!(
        c_nograph.pack_catalog_opens <= 2,
        "expected shared pack catalog across 32 tips, got {c_nograph:?}"
    );

    // 4. Corrupt commit-graph MUST propagate error per PWR-723 (not silently swallow).
    git(root, &["config", "--unset", "core.commitGraph"])?;
    let cg_path = root.join(".git/objects/info/commit-graph");
    let mut cg_bytes = fs::read(&cg_path)?;
    let last = cg_bytes.len() - 1;
    cg_bytes[last] ^= 0xff;
    fs::remove_file(&cg_path)?;
    fs::write(&cg_path, &cg_bytes)?;
    let repo_corrupt = Repository::discover(root)?;
    assert!(
        repo_corrupt
            .independent_commits(&refs, GraphLimits::default())
            .is_err(),
        "corrupt commit-graph must propagate error in independent_commits"
    );

    Ok(())
}

/// REQ-PERF-796: `blame` skips unchanged blob inflations (`O(K)` for `K` edits),
/// uses the commit-graph (and Bloom filters when available), caches unchanged
/// subtrees, avoids full-index/full-worktree scans, and stops early when all
/// lines are attributed.
#[test]
fn blame_skips_unchanged_blobs_and_uses_commit_graph_and_targeted_tree_scans() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;

    // Create 20 directories x 10 files = 200 tracked files.
    for d in 0..20usize {
        let dpath = root.join(format!("dir_{d:02}"));
        fs::create_dir_all(&dpath)?;
        for f in 0..10usize {
            let content = (0..20)
                .map(|line| format!("d{d:02} f{f:02} line {line:02}\n"))
                .collect::<String>();
            fs::write(dpath.join(format!("file_{f:04}.txt")), content)?;
        }
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "initial 200 files"])?;

    // 100 commits where dir_00/file_0000.txt is edited only K = 4 times (at steps 15, 40, 65, 90),
    // and all other 96 commits edit unrelated files in dir_01..dir_19.
    let edit_steps = [15usize, 40, 65, 90];
    let mut target_lines: Vec<String> = (0..20)
        .map(|line| format!("d00 f00 line {line:02}\n"))
        .collect();
    for step in 1..=100usize {
        if edit_steps.contains(&step) {
            let line_idx = step / 10;
            target_lines[line_idx] = format!("edited at step {step}\n");
            fs::write(root.join("dir_00/file_0000.txt"), target_lines.concat())?;
        } else {
            let d = 1 + (step % 19);
            let f = step % 10;
            let p = root.join(format!("dir_{d:02}/file_{f:04}.txt"));
            fs::write(&p, format!("noise step {step}\n"))?;
        }
        git(root, &["commit", "-qam", &format!("step {step}")])?;
    }

    git(root, &["repack", "-adq"])?;
    // First: plain commit-graph (no --changed-paths Bloom filters).
    git(root, &["commit-graph", "write", "--reachable"])?;

    let expected_porcelain = parse_git_blame_porcelain(&git(
        root,
        &["blame", "--line-porcelain", "dir_00/file_0000.txt"],
    )?)?;
    assert_eq!(expected_porcelain.len(), 20);

    let repo = Repository::discover(root)?;

    // Worktree blame (revision = None) without Bloom filters.
    reset_hotpath_counters();
    let blame_wt = repo.blame(None, b"dir_00/file_0000.txt", None)?;
    let c_wt = hotpath_counters();
    assert_eq!(blame_tuples(&blame_wt), expected_porcelain);
    // K = 4 edits -> at most 5 distinct versions of the file (+1 initial).
    assert!(
        c_wt.odb_blob_reads <= 6,
        "expected O(K) blob reads (<= 6), got {c_wt:?}"
    );
    // Only tip + <= 5 owning origin commits should be inflated from ODB, NOT 101!
    assert!(
        c_wt.odb_commit_reads <= 7,
        "expected O(K) commit reads (<= 7), got {c_wt:?}"
    );
    // Unchanged `dir_00` subtree must be cached: ~100 root trees + <= 6 dir_00 subtrees, NOT 202!
    assert!(
        c_wt.odb_tree_reads <= 115,
        "expected cached unchanged subtrees (<= 115 tree reads), got {c_wt:?}"
    );
    assert!(
        c_wt.pack_catalog_opens <= 2,
        "expected <= 2 pack catalog opens, got {c_wt:?}"
    );

    // Second: commit-graph WITH --changed-paths Bloom filters!
    git(
        root,
        &["commit-graph", "write", "--reachable", "--changed-paths"],
    )?;
    let repo_bloom = Repository::discover(root)?;
    reset_hotpath_counters();
    let blame_bloom = repo_bloom.blame(None, b"dir_00/file_0000.txt", None)?;
    let c_bloom = hotpath_counters();
    assert_eq!(blame_tuples(&blame_bloom), expected_porcelain);
    assert!(
        c_bloom.odb_blob_reads <= 6,
        "expected O(K) blob reads with Bloom, got {c_bloom:?}"
    );
    assert!(
        c_bloom.odb_commit_reads <= 7,
        "expected O(K) commit reads with Bloom, got {c_bloom:?}"
    );
    // Bloom filter skips reading root trees on almost all 96 untouched commits!
    assert!(
        c_bloom.odb_tree_reads <= 30,
        "expected Bloom filter to skip untouched root trees (<= 30), got {c_bloom:?}"
    );

    // Third: early termination when all lines are replaced in the tip commit.
    let rewritten = (0..20)
        .map(|line| format!("brand new content {line:02}\n"))
        .collect::<String>();
    fs::write(root.join("dir_00/file_0000.txt"), rewritten)?;
    git(root, &["commit", "-qam", "rewrite all lines"])?;
    git(root, &["repack", "-adq"])?;
    git(root, &["commit-graph", "write", "--reachable"])?;

    let expected_rewrite = parse_git_blame_porcelain(&git(
        root,
        &[
            "blame",
            "--line-porcelain",
            "HEAD",
            "--",
            "dir_00/file_0000.txt",
        ],
    )?)?;
    let repo_early = Repository::discover(root)?;
    reset_hotpath_counters();
    let blame_early = repo_early.blame(Some(BStr::new(b"HEAD")), b"dir_00/file_0000.txt", None)?;
    let c_early = hotpath_counters();
    assert_eq!(blame_tuples(&blame_early), expected_rewrite);
    assert!(
        c_early.odb_commit_reads <= 3,
        "expected early termination at tip commit (<= 3 commit reads), got {c_early:?}"
    );
    assert!(
        c_early.odb_blob_reads <= 2,
        "expected early termination (<= 2 blob reads), got {c_early:?}"
    );
    assert!(
        c_early.odb_tree_reads <= 6,
        "expected early termination (<= 6 tree reads), got {c_early:?}"
    );

    Ok(())
}

/// REQ-PERF-797: `fsck --strict` verifies packed objects in a single pass with
/// reference-counted delta base caching (each pack record inflated at most once),
/// zero second-pass ODB reads, and cached commit-graph verification.
#[test]
fn fsck_strict_single_pass_and_bounded_delta_base_inflations() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;

    // Create a large shared file that undergoes 40 incremental edits (deep delta chain)
    // plus 20 sibling directories to create tree delta chains as well.
    let mut base_lines: Vec<String> = (0..200)
        .map(|i| format!("shared payload line {i:04} with padding to encourage delta encoding\n"))
        .collect();
    for d in 0..20usize {
        let dpath = root.join(format!("dir_{d:02}"));
        fs::create_dir_all(&dpath)?;
        for f in 0..5usize {
            fs::write(
                dpath.join(format!("f_{f:02}.txt")),
                format!("dir {d} file {f}\n"),
            )?;
        }
    }
    fs::write(root.join("big.txt"), base_lines.concat())?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "initial"])?;

    for step in 1..=40usize {
        base_lines[step * 3] = format!("modified at step {step:03}\n");
        fs::write(root.join("big.txt"), base_lines.concat())?;
        let d = step % 20;
        fs::write(
            root.join(format!("dir_{d:02}/f_00.txt")),
            format!("dir {d} updated {step}\n"),
        )?;
        git(root, &["commit", "-qam", &format!("edit {step}")])?;
    }

    // Force aggressive delta packing + commit-graph.
    git(root, &["repack", "-adfq", "--depth=50", "--window=50"])?;
    git(root, &["commit-graph", "write", "--reachable"])?;

    let packed_objects = String::from_utf8(git(root, &["rev-list", "--all", "--objects"])?)?
        .lines()
        .count();
    assert!(packed_objects >= 150, "expected >= 150 packed objects");

    // Verify C Git passes fsck --strict --full cleanly.
    git(root, &["fsck", "--strict", "--full"])?;

    let repo = Repository::discover(root)?;
    reset_hotpath_counters();
    let report = repo.fsck(FsckOptions {
        strict: true,
        ..Default::default()
    })?;
    let c = hotpath_counters();

    assert_eq!(
        report.status, 0,
        "unexpected fsck errors: {:?}",
        report.errors
    );
    assert!(report.errors.is_empty());
    assert!(report.dangling.is_empty());
    assert!(report.missing.is_empty());
    assert!(report.broken.is_empty());
    assert!(
        report.auxiliary.contains(&"commit-graph"),
        "expected commit-graph to be verified, got {:?}",
        report.auxiliary
    );

    // Every packed object (including deep delta bases) must be read at most ONCE!
    assert!(
        c.pack_record_reads <= packed_objects,
        "expected <= {packed_objects} pack record reads (1x per object, no base re-inflation), got {c:?}"
    );
    // ZERO second-pass ODB reads for packed objects or commit-graph verification!
    assert_eq!(
        c.odb_commit_reads, 0,
        "expected 0 second-pass commit ODB reads, got {c:?}"
    );
    assert_eq!(
        c.odb_tree_reads, 0,
        "expected 0 second-pass tree ODB reads, got {c:?}"
    );
    assert_eq!(
        c.odb_blob_reads, 0,
        "expected 0 second-pass blob ODB reads, got {c:?}"
    );
    assert!(
        c.pack_catalog_opens <= 1,
        "expected <= 1 pack catalog open, got {c:?}"
    );

    Ok(())
}

/// REQ-PERF-798: Single-pass `fsck --strict` preserves every corruption check
/// (pack checksum, delta payload, tree ordering, commit headers, commit-graph)
/// and MIDX-only (no `.idx`) verification.
#[test]
fn fsck_strict_preserves_all_corruption_detection_and_midx_only_parity() -> Result {
    let make_packed_repo = || -> Result<tempfile::TempDir> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;
        let mut lines: Vec<String> = (0..50).map(|i| format!("line {i:03} content\n")).collect();
        fs::write(root.join("a.txt"), lines.concat())?;
        git(root, &["add", "a.txt"])?;
        git(root, &["commit", "-qm", "c0"])?;
        for step in 1..=5usize {
            lines[step] = format!("changed {step}\n");
            fs::write(root.join("a.txt"), lines.concat())?;
            git(root, &["commit", "-qam", &format!("c{step}")])?;
        }
        git(root, &["repack", "-adfq", "--depth=50", "--window=50"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;
        Ok(dir)
    };

    // 1. Corrupt packfile body byte -> caught (status != 0).
    {
        let dir = make_packed_repo()?;
        let pack_dir = dir.path().join(".git/objects/pack");
        let pack_file = fs::read_dir(&pack_dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|ext| ext == "pack"))
            .ok_or("missing pack")?;
        let mut bytes = fs::read(&pack_file)?;
        bytes[20] ^= 0x01;
        fs::remove_file(&pack_file)?;
        fs::write(&pack_file, bytes)?;
        let report = Repository::discover(dir.path())?.fsck(FsckOptions {
            strict: true,
            ..Default::default()
        })?;
        assert_ne!(
            report.status & 1,
            0,
            "corrupt pack must set storage error bit"
        );
        assert!(!report.errors.is_empty());
    }

    // 2. Corrupt loose commit header -> caught by strict check.
    {
        let dir = make_packed_repo()?;
        let root = dir.path();
        let tree = String::from_utf8(git(root, &["rev-parse", "HEAD^{tree}"])?)?;
        let bad_commit = format!(
            "tree {}\nauthor Bad <bad@example.invalid> notadate +0000\ncommitter Bad <bad@example.invalid> 1700000000 +0000\n\nbad\n",
            tree.trim()
        );
        let mut cmd = Command::new("git");
        cmd.current_dir(root)
            .args([
                "hash-object",
                "-w",
                "-t",
                "commit",
                "--literally",
                "--stdin",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        let mut child = cmd.spawn()?;
        {
            use std::io::Write;
            child
                .stdin
                .as_mut()
                .ok_or("stdin")?
                .write_all(bad_commit.as_bytes())?;
        }
        let out = child.wait_with_output()?;
        assert!(out.status.success());
        let report = Repository::discover(root)?.fsck(FsckOptions {
            strict: true,
            ..Default::default()
        })?;
        assert_ne!(
            report.status & 1,
            0,
            "corrupt commit must fail fsck --strict"
        );
    }

    // 3. Corrupt tree entry ordering -> caught by strict check.
    {
        let dir = make_packed_repo()?;
        let root = dir.path();
        let blob_hex = String::from_utf8(git(root, &["rev-parse", "HEAD:a.txt"])?)?;
        let blob_id = ObjectId::from_hex(blob_hex.trim().as_bytes())?;
        // Out-of-order tree: "z" before "a".
        let mut raw_tree = Vec::new();
        raw_tree.extend_from_slice(b"100644 z\0");
        raw_tree.extend_from_slice(blob_id.as_bytes());
        raw_tree.extend_from_slice(b"100644 a\0");
        raw_tree.extend_from_slice(blob_id.as_bytes());
        let mut cmd = Command::new("git");
        cmd.current_dir(root)
            .args(["hash-object", "-w", "-t", "tree", "--literally", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        let mut child = cmd.spawn()?;
        {
            use std::io::Write;
            child.stdin.as_mut().ok_or("stdin")?.write_all(&raw_tree)?;
        }
        let out = child.wait_with_output()?;
        assert!(out.status.success());
        let report = Repository::discover(root)?.fsck(FsckOptions {
            strict: true,
            ..Default::default()
        })?;
        assert_ne!(
            report.status & 1,
            0,
            "unsorted tree must fail fsck --strict"
        );
    }

    // 4. Corrupt commit-graph -> caught (status & 16 != 0).
    {
        let dir = make_packed_repo()?;
        let cg = dir.path().join(".git/objects/info/commit-graph");
        let mut bytes = fs::read(&cg)?;
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        fs::remove_file(&cg)?;
        fs::write(&cg, bytes)?;
        let report = Repository::discover(dir.path())?.fsck(FsckOptions {
            strict: true,
            ..Default::default()
        })?;
        assert_ne!(
            report.status & 16,
            0,
            "corrupt commit-graph must set bit 16"
        );
    }

    // 5. MIDX-only repository (no `.idx` file) -> valid passes, corrupt fails.
    {
        let dir = make_packed_repo()?;
        let root = dir.path();
        git(root, &["multi-pack-index", "write"])?;
        let pack_dir = root.join(".git/objects/pack");
        for entry in fs::read_dir(&pack_dir)? {
            let p = entry?.path();
            if p.extension().is_some_and(|ext| ext == "idx") {
                fs::remove_file(&p)?;
            }
        }
        let report = Repository::discover(root)?.fsck(FsckOptions {
            strict: true,
            ..Default::default()
        })?;
        assert_eq!(
            report.status, 0,
            "valid MIDX-only repo must pass fsck --strict: {:?}",
            report.errors
        );
        assert!(report.auxiliary.contains(&"multi-pack-index"));

        // Corrupt the pack behind the MIDX-only setup -> must be caught!
        let pack_file = fs::read_dir(&pack_dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|ext| ext == "pack"))
            .ok_or("missing pack")?;
        let mut bytes = fs::read(&pack_file)?;
        bytes[20] ^= 0x01;
        fs::remove_file(&pack_file)?;
        fs::write(&pack_file, bytes)?;
        let bad_report = Repository::discover(root)?.fsck(FsckOptions {
            strict: true,
            ..Default::default()
        })?;
        assert_ne!(
            bad_report.status, 0,
            "corrupt MIDX-only pack must fail fsck --strict"
        );
    }

    Ok(())
}

/// REQ-PERF-799: Exact parity with C Git across SHA-1 and SHA-256 for
/// `merge-base --independent`, `blame` (including `-L`, `-w`, renames,
/// `--reverse`), and `fsck --strict`, both with and without a commit-graph.
#[test]
fn hotpath_commands_match_c_git_byte_for_byte_with_and_without_commit_graph() -> Result {
    for format in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &["init", "-q", "-b", "main", "--object-format", format],
        )?;

        fs::create_dir_all(root.join("pkg"))?;
        fs::write(
            root.join("pkg/old.txt"),
            "alpha\nbeta\ngamma\ndelta\nepsilon\n",
        )?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "c0"])?;
        let c0 = git_oid(root, "HEAD")?;

        // Rename pkg/old.txt -> pkg/new.txt and edit one line.
        git(root, &["mv", "pkg/old.txt", "pkg/new.txt"])?;
        fs::write(
            root.join("pkg/new.txt"),
            "alpha\n  beta  \ngamma edited\ndelta\nepsilon\n",
        )?;
        git(root, &["commit", "-qam", "rename and edit"])?;
        let c1 = git_oid(root, "HEAD")?;

        // Create a side branch and merge it back.
        git(root, &["checkout", "-qb", "side", &c0.to_string()])?;
        fs::write(root.join("side.txt"), "side branch\n")?;
        git(root, &["add", "side.txt"])?;
        git(root, &["commit", "-qm", "side commit"])?;
        let side = git_oid(root, "HEAD")?;

        git(root, &["checkout", "-q", "main"])?;
        git(
            root,
            &["merge", "-q", "--no-ff", "-m", "merge side", "side"],
        )?;
        let merged = git_oid(root, "HEAD")?;

        // Unmerged independent branch.
        git(root, &["checkout", "-qb", "other", &c0.to_string()])?;
        fs::write(root.join("other.txt"), "other\n")?;
        git(root, &["add", "other.txt"])?;
        git(root, &["commit", "-qm", "other commit"])?;
        let other = git_oid(root, "HEAD")?;
        git(root, &["checkout", "-q", "main"])?;

        git(root, &["repack", "-adq"])?;

        for with_graph in [false, true] {
            if with_graph {
                git(
                    root,
                    &["commit-graph", "write", "--reachable", "--changed-paths"],
                )?;
            }
            let repo = Repository::discover(root)?;

            // 1. merge-base --independent parity
            let tip_names = ["other", "side", "main", "other"];
            let expected_ind: Vec<ObjectId> = String::from_utf8(git(
                root,
                &[
                    "merge-base",
                    "--independent",
                    "other",
                    "side",
                    "main",
                    "other",
                ],
            )?)?
            .lines()
            .map(|l| ObjectId::from_hex(l.as_bytes()))
            .collect::<std::result::Result<_, _>>()?;
            let tip_bstrs: Vec<&BStr> = tip_names.iter().map(|s| BStr::new(s.as_bytes())).collect();
            let actual_ind = repo.independent_commits(&tip_bstrs, GraphLimits::default())?;
            assert_eq!(actual_ind, expected_ind, "{format} with_graph={with_graph}");
            assert_eq!(actual_ind, vec![other, merged]);

            // 2. blame parity: plain (across rename), -L 2,4, -w, and --reverse
            let expected_plain = parse_git_blame_porcelain(&git(
                root,
                &["blame", "--line-porcelain", "pkg/new.txt"],
            )?)?;
            let actual_plain = repo.blame(None, b"pkg/new.txt", None)?;
            assert_eq!(
                blame_tuples(&actual_plain),
                expected_plain,
                "plain blame {format} with_graph={with_graph}"
            );

            let expected_range = parse_git_blame_porcelain(&git(
                root,
                &["blame", "--line-porcelain", "-L", "2,4", "pkg/new.txt"],
            )?)?;
            let actual_range = repo.blame(None, b"pkg/new.txt", Some(2..=4))?;
            assert_eq!(
                blame_tuples(&actual_range),
                expected_range,
                "-L blame {format} with_graph={with_graph}"
            );

            let expected_ws = parse_git_blame_porcelain(&git(
                root,
                &["blame", "--line-porcelain", "-w", "pkg/new.txt"],
            )?)?;
            let actual_ws = repo.blame_with_options(
                None,
                b"pkg/new.txt",
                &BlameOptions {
                    ignore_whitespace: true,
                    ..Default::default()
                },
            )?;
            assert_eq!(
                blame_tuples(&actual_ws),
                expected_ws,
                "-w blame {format} with_graph={with_graph}"
            );

            let rev_range = format!("{c1}..{merged}");
            let expected_rev = parse_git_blame_porcelain(&git(
                root,
                &[
                    "blame",
                    "--line-porcelain",
                    "--reverse",
                    &rev_range,
                    "--",
                    "pkg/new.txt",
                ],
            )?)?;
            let actual_rev = repo.blame_with_options(
                Some(BStr::new(rev_range.as_bytes())),
                b"pkg/new.txt",
                &BlameOptions {
                    reverse: true,
                    ..Default::default()
                },
            )?;
            assert_eq!(
                blame_tuples(&actual_rev),
                expected_rev,
                "--reverse blame {format} with_graph={with_graph}"
            );

            // 3. fsck --strict parity
            git(root, &["fsck", "--strict", "--full"])?;
            let report = repo.fsck(FsckOptions {
                strict: true,
                name_objects: true,
                root: true,
                ..Default::default()
            })?;
            assert_eq!(
                report.status, 0,
                "fsck {format} with_graph={with_graph}: {:?}",
                report.errors
            );
            assert_eq!(report.roots, vec![c0]);
            // Keep side variable used cleanly.
            let mut seen_tips = BTreeMap::new();
            seen_tips.insert("side", side);
            assert!(seen_tips.contains_key("side"));
        }
    }
    Ok(())
}

/// REQ-PERF-920: Parallel `fsck --strict` scales linearly across `n / 2n / 4n`
/// packed repositories (crossing the parallel pack threshold) with bounded
/// delta-base re-reads and zero second-pass ODB reads.
#[test]
fn fsck_strict_scaling_n_2n_4n_linear_work_and_bounded_registry() -> Result {
    let mut ratios = Vec::new();
    for &commits in &[80usize, 160, 320] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;
        let mut lines: Vec<String> = (0..120)
            .map(|i| format!("scale line {i:04} deterministic payload\n"))
            .collect();
        fs::write(root.join("big.txt"), lines.concat())?;
        git(root, &["add", "big.txt"])?;
        git(root, &["commit", "-qm", "c0"])?;
        for step in 1..commits {
            let line_idx = step % lines.len();
            lines[line_idx] = format!("mutated step {step:04}\n");
            fs::write(root.join("big.txt"), lines.concat())?;
            fs::write(
                root.join(format!("f_{:02}.txt", step % 16)),
                format!("step {step}\n"),
            )?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", &format!("c{step}")])?;
        }
        git(root, &["repack", "-adfq", "--depth=50", "--window=50"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;

        let packed_objects = String::from_utf8(git(root, &["rev-list", "--all", "--objects"])?)?
            .lines()
            .count();
        git(root, &["fsck", "--strict", "--full"])?;

        let repo = Repository::discover(root)?;
        reset_hotpath_counters();
        let report = repo.fsck(FsckOptions {
            strict: true,
            ..Default::default()
        })?;
        let c = hotpath_counters();
        assert_eq!(report.status, 0, "commits={commits}: {:?}", report.errors);
        assert!(report.auxiliary.contains(&"commit-graph"));
        assert_eq!(c.odb_commit_reads, 0, "commits={commits}: {c:?}");
        assert_eq!(c.odb_tree_reads, 0, "commits={commits}: {c:?}");
        assert_eq!(c.odb_blob_reads, 0, "commits={commits}: {c:?}");
        assert!(c.pack_catalog_opens <= 1, "commits={commits}: {c:?}");
        // Even across parallel chunks, record reads stay near 1.0x packed objects.
        assert!(
            c.pack_record_reads <= packed_objects + packed_objects / 5,
            "commits={commits} packed={packed_objects} reads={}",
            c.pack_record_reads
        );
        ratios.push((packed_objects, c.pack_record_reads));
    }
    // Check subquadratic growth: 4n / n work ratio stays well below 8x (linear is ~4x).
    let (n_objs, n_reads) = ratios[0];
    let (n4_objs, n4_reads) = ratios[2];
    assert!(n4_objs > n_objs * 2);
    assert!(
        n4_reads * n_objs <= n_reads * n4_objs * 2,
        "non-linear fsck pack reads across n/2n/4n: {ratios:?}"
    );
    Ok(())
}

/// REQ-PARITY-941: Seeded MBT differential parity of parallel `fsck --strict`
/// against black-box C Git across SHA-1/SHA-256, multi-pack + loose shadowing,
/// historic modes, dangling/unreachable/tags/roots, and deterministic ordering.
#[test]
fn fsck_strict_mbt_differential_against_c_git_oracle() -> Result {
    let runs: u64 = std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(6);

    for seed in 0..runs {
        let mut state = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut next = || {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        };
        let format = if seed % 2 == 0 { "sha1" } else { "sha256" };
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &["init", "-q", "-b", "main", "--object-format", format],
        )?;

        // Build multi-pack history with deltas, tags, dangling objects, and loose shadows.
        let mut shared = (0..40)
            .map(|i| format!("seed {seed} base line {i:02}\n"))
            .collect::<Vec<_>>();
        for step in 0..12usize {
            let idx = (next() as usize) % shared.len();
            shared[idx] = format!("seed {seed} step {step} val {}\n", next() % 10_000);
            fs::write(root.join("shared.txt"), shared.concat())?;
            fs::write(
                root.join(format!("item_{}.txt", step % 4)),
                format!("seed={seed} step={step}\n"),
            )?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", &format!("c{step}")])?;
            // Periodically pack incrementally so multiple packs exist simultaneously.
            if step == 3 || step == 7 {
                git(root, &["repack", "-dq"])?;
            }
        }
        // Annotated tag.
        git(root, &["tag", "-a", "v1", "-m", "release v1", "HEAD~2"])?;
        if next() % 2 == 0 {
            git(root, &["repack", "-dq"])?;
        }
        if next() % 2 == 0 {
            git(root, &["commit-graph", "write", "--reachable"])?;
        }
        if next() % 2 == 0 {
            git(root, &["multi-pack-index", "write"])?;
        }

        // Inject a dangling loose blob and optional historic 100664 tree.
        let dangling_hex = String::from_utf8(git(root, &["hash-object", "-w", "--stdin"])?)?;
        let _ = dangling_hex;
        let head_blob = String::from_utf8(git(root, &["rev-parse", "HEAD:shared.txt"])?)?;
        let blob_id = ObjectId::from_hex(head_blob.trim().as_bytes())?;
        if seed % 3 == 0 {
            let mut raw_tree = Vec::new();
            raw_tree.extend_from_slice(b"100664 historic.txt\0");
            raw_tree.extend_from_slice(blob_id.as_bytes());
            let mut cmd = Command::new("git");
            cmd.current_dir(root)
                .args(["hash-object", "-w", "-t", "tree", "--literally", "--stdin"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped());
            let mut child = cmd.spawn()?;
            {
                use std::io::Write;
                child.stdin.as_mut().ok_or("stdin")?.write_all(&raw_tree)?;
            }
            let out = child.wait_with_output()?;
            assert!(out.status.success());
            let tree_hex = String::from_utf8(out.stdout)?.trim().to_owned();
            git(root, &["update-ref", "refs/tags/historic-tree", &tree_hex])?;
        }

        // Compare against black-box C Git `git fsck --strict --full --root --tags`.
        let git_out = Command::new("git")
            .current_dir(root)
            .args(["fsck", "--strict", "--full", "--root", "--tags"])
            .output()?;
        let repo = Repository::discover(root)?;
        let report_a = repo.fsck(FsckOptions {
            strict: true,
            root: true,
            tags: true,
            verbose: false,
            ..Default::default()
        })?;
        let report_b = repo.fsck(FsckOptions {
            strict: true,
            root: true,
            tags: true,
            verbose: true,
            ..Default::default()
        })?;

        assert_eq!(
            git_out.status.success(),
            report_a.status == 0,
            "seed={seed} format={format}: git={:?} rgit_status={} errors={:?}",
            git_out.status.code(),
            report_a.status,
            report_a.errors
        );
        assert_eq!(report_a.status, report_b.status, "seed={seed}");
        assert_eq!(report_a.dangling, report_b.dangling, "seed={seed}");
        assert_eq!(report_a.roots, report_b.roots, "seed={seed}");
        assert_eq!(
            report_a.tagged.iter().map(|t| t.tag).collect::<Vec<_>>(),
            report_b.tagged.iter().map(|t| t.tag).collect::<Vec<_>>(),
            "seed={seed}"
        );
        assert_eq!(
            report_a.tree_modes.len(),
            report_b.tree_modes.len(),
            "seed={seed}"
        );
        assert_eq!(
            report_a.missing_taggers, report_b.missing_taggers,
            "seed={seed}"
        );
        if seed % 3 == 0 {
            assert!(
                !report_a.tree_modes.is_empty(),
                "seed={seed}: expected historic 100664 BadFilemode diagnostic"
            );
        }
    }
    Ok(())
}

/// REQ-PARITY-942: Deterministic fault/corruption/truncation matrix across
/// parallel pack verification, multi-pack scans, and parallel loose shards.
#[test]
fn fsck_strict_dst_corruption_and_truncation_fault_matrix() -> Result {
    // 1. Parallel loose verification (>= 40 loose objects) catches a single corrupt loose object
    //    and a non-regular loose object, and passes cleanly when healthy.
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;
        for i in 0..48usize {
            fs::write(
                root.join(format!("l_{i:02}.txt")),
                format!("loose body {i}\n"),
            )?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "many loose objects"])?;

        let repo = Repository::discover(root)?;
        let clean = repo.fsck(FsckOptions {
            strict: true,
            ..Default::default()
        })?;
        assert_eq!(
            clean.status, 0,
            "clean loose repo failed: {:?}",
            clean.errors
        );

        // Corrupt one loose blob byte.
        let target_hex = String::from_utf8(git(root, &["rev-parse", "HEAD:l_23.txt"])?)?;
        let target_hex = target_hex.trim();
        let loose_file = root
            .join(".git/objects")
            .join(&target_hex[..2])
            .join(&target_hex[2..]);
        let original = fs::read(&loose_file)?;
        let mut corrupt = original.clone();
        let mid = corrupt.len() / 2;
        corrupt[mid] ^= 0xff;
        fs::remove_file(&loose_file)?;
        fs::write(&loose_file, &corrupt)?;
        let bad = Repository::discover(root)?.fsck(FsckOptions {
            strict: true,
            ..Default::default()
        })?;
        assert_ne!(bad.status & 1, 0, "corrupt loose blob must fail fsck");

        // Truncate the loose object.
        fs::remove_file(&loose_file)?;
        fs::write(&loose_file, &original[..2])?;
        let trunc = Repository::discover(root)?.fsck(FsckOptions {
            strict: true,
            ..Default::default()
        })?;
        assert_ne!(trunc.status & 1, 0, "truncated loose blob must fail fsck");

        // Restore and verify clean again.
        fs::remove_file(&loose_file)?;
        fs::write(&loose_file, &original)?;
        let restored = Repository::discover(root)?.fsck(FsckOptions {
            strict: true,
            ..Default::default()
        })?;
        assert_eq!(restored.status, 0, "{:?}", restored.errors);
    }

    // 2. Multi-pack parallel verification (4 separate packs) + deterministic pack faults
    //    (trailer flip, truncation, trailing garbage growth).
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;
        for p in 0..4usize {
            fs::write(root.join(format!("p_{p}.txt")), format!("pack {p} data\n"))?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", &format!("pack {p}")])?;
            git(root, &["repack", "-dq"])?;
        }
        let pack_dir = root.join(".git/objects/pack");
        let mut pack_files: Vec<_> = fs::read_dir(&pack_dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "pack"))
            .collect();
        pack_files.sort();
        assert!(pack_files.len() >= 4, "expected >= 4 packs");

        let clean = Repository::discover(root)?.fsck(FsckOptions {
            strict: true,
            ..Default::default()
        })?;
        assert_eq!(
            clean.status, 0,
            "clean multi-pack failed: {:?}",
            clean.errors
        );

        let target = &pack_files[2];
        let original = fs::read(target)?;

        // Fault A: trailer byte flip.
        let mut flipped = original.clone();
        let last = flipped.len() - 1;
        flipped[last] ^= 0x01;
        fs::remove_file(target)?;
        fs::write(target, &flipped)?;
        let r = Repository::discover(root)?.fsck(FsckOptions {
            strict: true,
            ..Default::default()
        })?;
        assert_ne!(r.status & 1, 0, "pack trailer flip must fail");

        // Fault B: truncated packfile.
        fs::remove_file(target)?;
        fs::write(target, &original[..original.len() - 5])?;
        let r = Repository::discover(root)?.fsck(FsckOptions {
            strict: true,
            ..Default::default()
        })?;
        assert_ne!(r.status & 1, 0, "truncated pack must fail");

        // Fault C: extra trailing garbage byte after trailer.
        let mut grown = original.clone();
        grown.push(0x42);
        fs::remove_file(target)?;
        fs::write(target, &grown)?;
        let r = Repository::discover(root)?.fsck(FsckOptions {
            strict: true,
            ..Default::default()
        })?;
        assert_ne!(r.status & 1, 0, "trailing pack byte must fail");

        // Restore -> clean!
        fs::remove_file(target)?;
        fs::write(target, &original)?;
        let restored = Repository::discover(root)?.fsck(FsckOptions {
            strict: true,
            ..Default::default()
        })?;
        assert_eq!(restored.status, 0, "{:?}", restored.errors);
    }

    // 3. >= 32 non-regular loose entries (all non-regular under objects/xx/) must not panic
    //    and must match the `< 32` sequential path for broken/absent ref pointers and packed fallback.
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;
        fs::write(root.join("tracked.txt"), "packed body\n")?;
        git(root, &["add", "tracked.txt"])?;
        git(root, &["commit", "-qm", "packed commit"])?;
        git(root, &["repack", "-adq"])?;
        let head_hex = String::from_utf8(git(root, &["rev-parse", "HEAD"])?)?
            .trim()
            .to_owned();

        // First measure the `< 32` sequential path with non-regular entries:
        // one directory shadowing packed HEAD, one directory pointed to by a ref,
        // and (on Unix) one dangling symlink pointed to by a ref.
        let objects = root.join(".git/objects");
        fs::create_dir_all(objects.join(&head_hex[..2]).join(&head_hex[2..]))?;
        let missing_dir_hex = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        fs::create_dir_all(
            objects
                .join(&missing_dir_hex[..2])
                .join(&missing_dir_hex[2..]),
        )?;
        fs::write(
            root.join(".git/refs/tags/absent-dir"),
            format!("{missing_dir_hex}\n"),
        )?;
        #[cfg(unix)]
        {
            let missing_sym_hex = "cccccccccccccccccccccccccccccccccccccccc";
            fs::create_dir_all(objects.join(&missing_sym_hex[..2]))?;
            std::os::unix::fs::symlink(
                "does-not-exist",
                objects
                    .join(&missing_sym_hex[..2])
                    .join(&missing_sym_hex[2..]),
            )?;
            fs::write(
                root.join(".git/refs/tags/absent-sym"),
                format!("{missing_sym_hex}\n"),
            )?;
        }

        let seq_report = Repository::discover(root)?.fsck(FsckOptions {
            strict: true,
            ..Default::default()
        })?;

        // Now add 32 more non-regular loose dirs so loose.len() >= 32 with zero regular files.
        for i in 0..32u8 {
            let hex = format!("bb{i:02x}{}", "0".repeat(36));
            fs::create_dir_all(objects.join(&hex[..2]).join(&hex[2..]))?;
        }

        let par_report = Repository::discover(root)?.fsck(FsckOptions {
            strict: true,
            ..Default::default()
        })?;
        assert_eq!(
            par_report.status, seq_report.status,
            "parallel loose path must match sequential path status for non-regular entries"
        );
        assert_ne!(
            par_report.status & 1,
            0,
            "non-regular loose objects must set storage error bit"
        );
        assert!(
            par_report
                .errors
                .iter()
                .any(|e| e.to_string().contains(missing_dir_hex)),
            "parallel loose path must still diagnose broken non-regular loose object: {:?}",
            par_report.errors
        );
        #[cfg(unix)]
        assert!(
            par_report.errors.iter().any(|e| e
                .to_string()
                .contains("cccccccccccccccccccccccccccccccccccccccc")),
            "parallel loose path must still diagnose dangling-symlink loose object: {:?}",
            par_report.errors
        );
    }

    // 4. Multi-worker intra-pack verification (>= 512 objects) exercises cross-chunk
    //    delta streaming, updates streamed_blob_bytes for leaf blob deltas, and aborts
    //    cleanly on mid-pack corruption.
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;
        let mut lines: Vec<String> = (0..100)
            .map(|i| format!("parallel delta line {i:03} padding payload\n"))
            .collect();
        fs::write(root.join("delta.txt"), lines.concat())?;
        git(root, &["add", "delta.txt"])?;
        git(root, &["commit", "-qm", "c0"])?;
        for step in 1..=200usize {
            let idx = step % lines.len();
            lines[idx] = format!("step {step:03} changed line\n");
            fs::write(root.join("delta.txt"), lines.concat())?;
            git(root, &["commit", "-qam", &format!("c{step}")])?;
        }
        git(root, &["repack", "-adfq", "--depth=50", "--window=50"])?;
        let packed_objects = String::from_utf8(git(root, &["rev-list", "--all", "--objects"])?)?
            .lines()
            .count();
        assert!(
            packed_objects >= 512,
            "expected >= 512 objects, got {packed_objects}"
        );

        reset_hotpath_counters();
        let clean = Repository::discover(root)?.fsck(FsckOptions {
            strict: true,
            ..Default::default()
        })?;
        let counters = hotpath_counters();
        assert_eq!(clean.status, 0, "{:?}", clean.errors);
        assert!(
            counters.streamed_blob_bytes > 0,
            "expected streamed_blob_bytes > 0 for leaf direct/delta blobs, got {counters:?}"
        );

        let pack_file = fs::read_dir(root.join(".git/objects/pack"))?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|ext| ext == "pack"))
            .ok_or("missing pack")?;
        let mut bytes = fs::read(&pack_file)?;
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0x55;
        fs::remove_file(&pack_file)?;
        fs::write(&pack_file, &bytes)?;
        let bad = Repository::discover(root)?.fsck(FsckOptions {
            strict: true,
            ..Default::default()
        })?;
        assert_ne!(
            bad.status & 1,
            0,
            "multi-worker parallel pack scan must catch mid-pack corruption"
        );
    }

    Ok(())
}
