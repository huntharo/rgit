//! Work budgets at the CLI boundary. Use only synchronous local peers so the
//! command and its thread-local counters share the same invocation.
use crate::support::{Result, git};
use rgit_core::store::{HotpathCounters, hotpath_counters, reset_hotpath_counters};
use std::{collections::BTreeMap, fs, path::Path};

fn measured(root: &Path, args: &[&str]) -> (HotpathCounters, Vec<u8>) {
    reset_hotpath_counters();
    let output = rgit_cli::run_in_process(rgit_cli::RunRequest {
        cwd: root.to_owned(),
        args: args.iter().map(Into::into).collect(),
        env: [
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_AUTHOR_NAME", "Test"),
            ("GIT_AUTHOR_EMAIL", "test@example.invalid"),
            ("GIT_COMMITTER_NAME", "Test"),
            ("GIT_COMMITTER_EMAIL", "test@example.invalid"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), Some(v.into())))
        .chain([(
            "GIT_CONFIG_GLOBAL".into(),
            Some(root.join("no-config").into_os_string()),
        )])
        .collect(),
        stdin: vec![],
    });
    assert_eq!(
        output.status_code,
        0,
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    (hotpath_counters(), output.stdout)
}

fn exercise(n: usize, padding: usize) -> Result<(u64, BTreeMap<String, HotpathCounters>)> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-b", "main"])?;
    git(root, &["commit", "--allow-empty", "-m", "base"])?;
    git(root, &["branch", "base"])?;
    let mut seed = 19u32;
    let bytes: Vec<_> = (0..padding)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect();
    fs::write(root.join("pad"), bytes)?;
    for i in 0..n {
        let dir = root.join(format!("d{i:03}"));
        fs::create_dir(&dir)?;
        fs::write(dir.join("file"), format!("needle {i}\n"))?;
    }
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-m", "files"])?;
    git(root, &["repack", "-ad"])?;
    let pack = fs::read_dir(root.join(".git/objects/pack"))?
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .find(|entry| entry.path().extension().is_some_and(|ext| ext == "pack"))
        .ok_or("missing pack")?
        .metadata()?
        .len();
    let mut counts = BTreeMap::new();
    let mut run = |repo: &Path, args: &[&str]| {
        let (c, out) = measured(repo, args);
        counts.insert(args[0].to_owned(), c);
        out
    };
    let grep = ["grep", "-n", "-F", "needle"];
    let (output, stats) = rgit_core::grep::with_worktree_stats(|| run(root, &grep));
    assert_eq!(output, git(root, &grep)?.stdout);
    assert_eq!(stats.file_opens, n + 1);
    let cached = measured(root, &["commit", "--allow-empty", "-m", "same"]).0;
    assert_eq!(
        (cached.tree_builds, cached.tree_writes, cached.pack_verifies),
        (0, 0, 0)
    );
    fs::write(root.join("d000/file"), "new\n")?;
    run(root, &["add", "-A", "-f"]);
    run(root, &["commit", "-m", "changed"]);
    let graph = ["commit-graph", "write", "--reachable", "--changed-paths"];
    run(root, &graph);
    assert_eq!(measured(root, &graph).0.bloom_diffs, 0);
    git(root, &["commit-graph", "verify"])?;
    run(
        root,
        &["repack", "-ad", "--write-midx", "--write-bitmap-index"],
    );
    git(root, &["multi-pack-index", "verify"])?;
    git(root, &["fsck", "--strict"])?;
    let remote = tempfile::tempdir()?;
    git(remote.path(), &["init", "--bare", "-b", "main"])?;
    let url = remote.path().to_str().ok_or("non-UTF8 temp path")?;
    run(root, &["push", url, "main"]);
    git(remote.path(), &["fsck", "--strict"])?;
    let reader = tempfile::tempdir()?;
    git(reader.path(), &["init", "-b", "main"])?;
    run(reader.path(), &["fetch", url, "main"]);
    git(root, &["checkout", "-q", "base"])?;
    run(root, &["checkout", "main"]);
    git(root, &["checkout", "-q", "base"])?;
    run(root, &["merge", "--ff-only", "main"]);
    git(root, &["reset", "--hard", "main~3"])?;
    run(root, &["pull", "--ff-only", url, "main"]);
    assert_eq!(
        git(root, &["rev-parse", "HEAD"])?.stdout,
        git(root, &["rev-parse", "main"])?.stdout
    );
    assert_eq!(counts["grep"].grep_paths, n + 1);
    assert_eq!(counts["add"].add_candidates, n + 1);
    assert_eq!(counts["commit"].tree_builds, 2);
    assert_eq!(counts["commit"].tree_writes, 2);
    assert!(counts["commit-graph"].bloom_diffs > 0);
    for key in ["repack", "push", "fetch"] {
        assert!(
            counts[key].pack_verifies > 0 && counts[key].pack_record_reads >= n,
            "{key} {:?}",
            counts[key]
        );
    }
    for key in ["merge", "pull", "checkout"] {
        assert_eq!((counts[key].tree_builds, counts[key].tree_writes), (0, 0));
        assert!(counts[key].odb_blob_reads >= n, "{key} {:?}", counts[key]);
    }
    Ok((pack, counts))
}

#[test]
fn lifecycle_work_scales_with_paths_and_pack_bytes() -> Result {
    let mut previous = BTreeMap::<String, HotpathCounters>::new();
    let mut bytes = 0;
    for (n, padding) in [(16, 32768), (32, 65536), (64, 131072), (64, 524288)] {
        let (pack, counts) = exercise(n, padding)?;
        assert!(pack > bytes * 3 / 2);
        bytes = pack;
        for (command, c) in counts {
            let routine = matches!(
                command.as_str(),
                "commit" | "checkout" | "merge" | "add" | "grep" | "commit-graph"
            );
            assert!(
                c.pack_verifies <= if routine { 0 } else { 4 },
                "{command} {c:?}"
            );
            assert!(c.pack_verify_bytes <= 5 * pack, "{command} {c:?}");
            assert!(
                c.odb_opens <= 32 && c.pack_catalog_opens <= 24,
                "{command} {c:?}"
            );
            let work = |w: HotpathCounters| {
                w.pack_record_reads
                    + w.object_reads
                    + w.tree_builds
                    + w.add_candidates
                    + w.tree_writes
                    + w.grep_paths
                    + w.packed_objects
                    + w.bloom_diffs
            };
            assert!(work(c) > 0 && work(c) <= 64 * n + 128, "{command} {c:?}");
            if let Some(old) = previous.insert(command.clone(), c) {
                assert!(
                    work(c)
                        <= if padding > 131072 {
                            work(old) + 16
                        } else {
                            5 * work(old) / 2 + 16
                        },
                    "{command} {old:?} -> {c:?}"
                );
                assert!(
                    c.odb_opens <= old.odb_opens + 3
                        && c.pack_catalog_opens <= old.pack_catalog_opens + 3,
                    "{command} {old:?} -> {c:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn fast_forward_only_checks_filters_on_projected_files() -> Result {
    let temp = tempfile::tempdir()?;
    let src = temp.path();
    git(src, &["init", "-b", "main"])?;
    fs::write(
        src.join(".gitattributes"),
        "*.dat filter=unused merge=unused\n*.raw filter=disabled -text\n",
    )?;
    fs::write(src.join("existing.raw"), "unchanged\n")?;
    git(src, &["add", "."])?;
    git(src, &["commit", "-m", "rules"])?;
    let reader = tempfile::tempdir()?;
    let url = src.to_str().ok_or("non-UTF8 temp path")?;
    git(reader.path(), &["clone", url, "."])?;
    fs::write(src.join("file"), "changed\n")?;
    git(src, &["add", "."])?;
    git(src, &["commit", "-m", "plain"])?;
    measured(reader.path(), &["pull", "--ff-only", "origin", "main"]);
    assert_eq!(fs::read(reader.path().join("file"))?, b"changed\n");
    let head = git(reader.path(), &["rev-parse", "HEAD"])?.stdout;
    git(reader.path(), &["config", "filter.unused.required", "true"])?;
    fs::write(src.join("file.dat"), "would require a driver\n")?;
    git(src, &["add", "."])?;
    git(src, &["commit", "-m", "filtered"])?;
    let output =
        crate::support::rgit_subprocess(reader.path(), &["pull", "--ff-only", "origin", "main"])?;
    assert!(!output.status.success());
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert!(
        diagnostic.contains("transport capability refused (Filter)"),
        "{diagnostic}"
    );
    assert_eq!(git(reader.path(), &["rev-parse", "HEAD"])?.stdout, head);
    assert!(!reader.path().join("file.dat").exists());
    Ok(())
}

/// Use the exact release binary under test. Debug builds have different
/// hashing costs and run only the deterministic work limits above.
#[cfg(unix)]
#[test]
fn benchmark_deadlines_and_release_ratios() -> Result {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut tests = std::process::Command::new("python3");
    tests.current_dir(root).args([
        "-m",
        "unittest",
        "scripts.test_replay_lifecycle_bench.Replay.test_setup_timeout_report",
        "scripts.test_replay_lifecycle_bench.Replay.test_other_suite_timeout",
        "scripts.test_replay_lifecycle_bench.Replay.test_ratio_budgets",
    ]);
    if !cfg!(debug_assertions) {
        tests
            .env("RGIT_RATIO_BINARY", env!("CARGO_BIN_EXE_rgit"))
            .arg("scripts.test_replay_lifecycle_bench.Replay.test_release_ratios");
    }
    let out = tests.output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

#[test]
fn packed_commit_rejects_damaged_records_and_truncation() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-b", "main"])?;
    fs::write(root.join("payload"), "selected blob\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "initial"])?;
    git(root, &["repack", "-ad"])?;
    let head = fs::read(root.join(".git/refs/heads/main"))?;
    let index = fs::read(root.join(".git/index"))?;
    let pack = fs::read_dir(root.join(".git/objects/pack"))?
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .find(|entry| entry.path().extension().is_some_and(|ext| ext == "pack"))
        .ok_or("missing pack")?
        .path();
    let idx = pack.with_extension("idx");
    let listing = git(
        root,
        &["verify-pack", "-v", idx.to_str().ok_or("index path")?],
    )?;
    let offset = std::str::from_utf8(&listing.stdout)?
        .lines()
        .find(|line| line.split_whitespace().nth(1) == Some("blob"))
        .and_then(|line| line.split_whitespace().nth(4))
        .ok_or("missing blob offset")?
        .parse::<usize>()?;
    let original = fs::read(&pack)?;
    fs::rename(&pack, pack.with_extension("bak"))?;
    let mut damaged = original.clone();
    damaged[offset + 1] ^= 1;
    for invalid in [&damaged[..], &original[..original.len() - 1]] {
        fs::write(&pack, invalid)?;
        let result =
            crate::support::rgit_subprocess(root, &["commit", "--allow-empty", "-m", "refuse"])?;
        assert!(!result.status.success());
        assert!(!result.stderr.is_empty());
        assert_eq!(fs::read(root.join(".git/refs/heads/main"))?, head);
        assert_eq!(fs::read(root.join(".git/index"))?, index);
    }
    fs::write(pack, original)?;
    measured(root, &["commit", "--allow-empty", "-m", "valid"]);
    Ok(())
}

/// A pair of branches touches two files among many unchanged directories.
/// A different tree in every directory of the grandparent makes a full
/// history walk observable even when the current snapshot is unchanged.
fn incremental_work(dirs: usize) -> Result<BTreeMap<String, HotpathCounters>> {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    git(root, &["init", "-b", "main"])?;
    for i in 0..dirs {
        let dir = root.join(format!("d{i}"));
        fs::create_dir(&dir)?;
        for j in 0..11 {
            fs::write(dir.join(format!("f{j}")), format!("old {i} {j}\n"))?;
        }
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "old"])?;
    for i in 0..dirs {
        fs::write(root.join(format!("d{i}/f0")), format!("base {i}\n"))?;
    }
    git(root, &["commit", "-am", "base"])?;
    git(root, &["repack", "-ad"])?;
    git(root, &["branch", "topic"])?;
    let remote = tempfile::tempdir()?;
    let url = remote.path().to_str().ok_or("non-UTF8 path")?;
    git(root, &["clone", "--bare", ".", url])?;
    // clone packs its initial refs. A subsequent push leaves a loose head.
    git(remote.path(), &["branch", "previous", "main"])?;
    let reader = tempfile::tempdir()?;
    git(reader.path(), &["clone", url, "."])?;
    let mut counts = BTreeMap::new();
    let mut run = |repo: &Path, args: &[&str]| {
        counts.insert(args[0].to_owned(), measured(repo, args).0);
    };
    fs::write(root.join("d0/f0"), "ours\n")?;
    run(root, &["add", "-A", "-f"]);
    // Exercise the complete header oracle even when add retained sibling IDs.
    crate::support::uncached_index(root)?;
    run(root, &["commit", "-m", "ours"]);
    run(root, &["push", url, "HEAD:refs/heads/next"]);
    git(remote.path(), &["fsck", "--strict"])?;
    run(reader.path(), &["pull", "--ff-only", "origin", "next"]);
    assert_eq!(fs::read(reader.path().join("d0/f0"))?, b"ours\n");
    git(root, &["checkout", "-q", "topic"])?;
    fs::write(root.join("d1/f0"), "theirs\n")?;
    git(root, &["commit", "-am", "theirs"])?;
    // Now the only advertised commit is a sibling, one edge beyond the
    // fork. Holding an unrelated writer's lock must leave it untouched.
    git(remote.path(), &["branch", "-D", "previous"])?;
    git(
        remote.path(),
        &["update-ref", "refs/heads/main", "refs/heads/next"],
    )?;
    let lock = remote.path().join("refs/heads/main.lock");
    fs::write(&lock, "another writer")?;
    let (sibling, _) = measured(root, &["push", url, "topic"]);
    assert!(sibling.odb_tree_reads <= dirs + 10, "{sibling:?}");
    assert_eq!(fs::read(&lock)?, b"another writer");
    fs::remove_file(lock)?;
    git(remote.path(), &["fsck", "--strict"])?;
    run(root, &["merge", "--no-ff", "--no-commit", "main"]);
    assert_eq!(fs::read(root.join("d0/f0"))?, b"ours\n");
    assert_eq!(fs::read(root.join("d1/f0"))?, b"theirs\n");
    assert_eq!(git(root, &["ls-files", "-u"])?.stdout, b"");
    git(root, &["fsck", "--strict"])?;
    Ok(counts)
}

#[test]
fn incremental_write_and_transfer_budgets() -> Result {
    let mut prior = BTreeMap::new();
    for dirs in [10, 100] {
        let counts = incremental_work(dirs)?;
        let n = 11 * dirs;
        assert_eq!(counts["add"].add_candidates, n);
        assert_eq!(counts["commit"].tree_builds, 2);
        assert_eq!(counts["commit"].tree_writes, 2);
        let commit = counts["commit"];
        assert_eq!(commit.header_lookups, n, "{commit:?}");
        assert_eq!(commit.odb_blob_reads, 0, "{commit:?}");
        assert_eq!(commit.loose_header_probes, 1, "{commit:?}");
        assert!(
            commit.pack_headers >= n - 1 && commit.pack_headers <= n * 2,
            "{commit:?}"
        );
        assert!(counts["merge"].odb_tree_reads <= dirs + 12, "{counts:?}");
        assert_eq!(counts["merge"].tree_builds, 2);
        assert!(counts["merge"].tree_writes <= 2, "{counts:?}");
        assert!(counts["push"].odb_tree_reads <= dirs + 10, "{counts:?}");
        for (key, c) in counts {
            let work = c.object_reads
                + c.pack_record_reads
                + c.pack_headers
                + c.add_candidates
                + c.tree_builds;
            eprintln!("{key} {dirs} directories, {work} operations {c:?}");
            assert!(work > 0 && work <= n * 10 + 128, "{key} {c:?}");
            assert!(c.odb_opens < 40 && c.pack_catalog_opens < 32, "{key} {c:?}");
            if let Some(small) = prior.insert(key.clone(), work) {
                assert!(work <= small * 14, "{key} {small} -> {work}");
            }
        }
    }
    Ok(())
}

/// Measure a fresh process for each command. Repeated large blobs keep
/// the physical pack tiny but expose checkout plans retaining every copy.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn large_tree_process_memory_is_bounded() -> Result {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    git(root, &["init", "-b", "main", "--object-format=sha256"])?;
    fs::write(root.join("pad"), vec![b'x'; 1024 * 1024])?;
    for i in 1..96 {
        fs::hard_link(root.join("pad"), root.join(format!("pad{i}")))?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "base"])?;
    git(root, &["branch", "topic"])?;
    git(root, &["repack", "-ad"])?;
    let remote = tempfile::tempdir()?;
    let url = remote.path().to_str().ok_or("non-UTF8 path")?;
    git(root, &["clone", "--bare", ".", url])?;
    let run = |args: &[&str]| -> Result {
        let output = std::process::Command::new("python3")
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", root.join("no-config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .args(["-c", r#"import resource, subprocess, sys
subprocess.run(sys.argv[1:], check=True, stdout=subprocess.DEVNULL)
print(resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss // (1024 if sys.platform == 'darwin' else 1))"#])
            .arg(env!("CARGO_BIN_EXE_rgit"))
            .args(args)
            .output()?;
        assert!(
            output.status.success(),
            "{args:?} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let kib = std::str::from_utf8(&output.stdout)?.trim().parse::<u64>()?;
        eprintln!("{args:?} peak {kib} KiB");
        assert!(kib > 0 && kib < 96 * 1024, "{args:?} peak {kib} KiB");
        Ok(())
    };
    fs::write(root.join("ours"), "ours\n")?;
    run(&["add", "-A"])?;
    run(&["commit", "-m", "ours"])?;
    run(&["push", url, "main"])?;
    git(root, &["checkout", "-q", "topic"])?;
    run(&["checkout", "--detach", "main"])?;
    assert_eq!(fs::read(root.join("ours"))?, b"ours\n");
    git(root, &["checkout", "-q", "topic"])?;
    run(&["pull", "--ff-only", url, "main"])?;
    assert_eq!(fs::read(root.join("ours"))?, b"ours\n");
    assert_eq!(fs::read(root.join("pad95"))?, vec![b'x'; 1024 * 1024]);
    git(root, &["reset", "--hard", "HEAD~1"])?;
    fs::write(root.join("theirs"), "theirs\n")?;
    git(root, &["add", "theirs"])?;
    git(root, &["commit", "-m", "theirs"])?;
    run(&["merge", "--no-ff", "--no-commit", "main"])?;
    assert_eq!(fs::read(root.join("ours"))?, b"ours\n");
    assert_eq!(fs::read(root.join("pad95"))?, vec![b'x'; 1024 * 1024]);
    git(root, &["fsck", "--strict"])?;
    Ok(())
}

#[test]
fn parallel_add_respects_required_driver_overrides() -> Result {
    use crate::support::rgit_subprocess;
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-b", "main"])?;
    fs::write(root.join(".gitattributes"), "*.dat filter=fixture\n")?;
    for dir in 0..8 {
        let sub = root.join(dir.to_string());
        fs::create_dir(&sub)?;
        for file in 0..65 {
            fs::write(sub.join(format!("{file}.dat")), "raw\n")?;
        }
    }
    let add = rgit_subprocess(root, &["add", "-A"])?;
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    assert_eq!(git(root, &["show", ":7/64.dat"])?.stdout, b"raw\n");
    let index = fs::read(root.join(".git/index"))?;
    fs::write(root.join("7/64.dat"), "updated\n")?;
    let reject = rgit_subprocess(root, &["-c", "filter.fixture.required=true", "add", "-A"])?;
    assert!(!reject.status.success());
    assert_eq!(fs::read(root.join(".git/index"))?, index);
    Ok(())
}

/// A packed five-commit advance and a true three-way merge. Only d0
/// changes. The local tracking tip is current so pull measures integration
/// without a separate incoming-pack connectivity walk.
#[test]
fn packed_subtree_pruning() -> Result {
    let mut previous = BTreeMap::new();
    for dirs in [24, 240] {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        git(root, &["init", "-b", "main"])?;
        for i in 0..dirs {
            let dir = root.join(format!("d{i}"));
            fs::create_dir(&dir)?;
            fs::write(dir.join("file"), format!("original {i}\n"))?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-m", "base"])?;
        git(root, &["branch", "base"])?;
        for i in 1..=5 {
            fs::write(root.join("d0/file"), format!("advance {i}\n"))?;
            git(root, &["commit", "-am", "advance"])?;
        }
        let remote = tempfile::tempdir()?;
        let url = remote.path().to_str().ok_or("non-UTF8 path")?;
        git(root, &["clone", "--bare", ".", url])?;
        git(root, &["remote", "add", "origin", url])?;
        git(root, &["update-ref", "refs/remotes/origin/main", "main"])?;
        git(root, &["update-ref", "refs/remotes/origin/base", "base"])?;
        git(root, &["checkout", "-qb", "ours", "base"])?;
        fs::write(root.join("d0/other"), b"local\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-m", "local"])?;
        git(root, &["repack", "-ad"])?;
        git(root, &["prune-packed"])?;
        git(root, &["checkout", "-q", "base"])?;
        let checkout = measured(root, &["checkout", "--detach", "main"]).0;
        assert_eq!(fs::read(root.join("d0/file"))?, b"advance 5\n");
        git(root, &["checkout", "-q", "base"])?;
        let reuse = measured(root, &["merge", "--no-ff", "--no-commit", "main"]).0;
        assert_eq!(reuse.tree_writes, 0);
        assert_eq!(
            git(root, &["write-tree"])?.stdout,
            git(root, &["rev-parse", "main^{tree}"])?.stdout
        );
        git(root, &["reset", "--hard", "base"])?;
        let pull = measured(root, &["pull", "--ff-only", "origin", "main"]).0;
        assert_eq!(
            git(root, &["rev-parse", "HEAD"])?.stdout,
            git(root, &["rev-parse", "main"])?.stdout
        );
        git(root, &["checkout", "-q", "ours"])?;
        let merge = measured(root, &["merge", "--no-ff", "--no-commit", "main"]).0;
        assert_eq!(fs::read(root.join("d0/file"))?, b"advance 5\n");
        assert_eq!(fs::read(root.join("d0/other"))?, b"local\n");
        assert_eq!(fs::read(root.join("d1/file"))?, b"original 1\n");
        assert_eq!(git(root, &["ls-files", "-u"])?.stdout, b"");
        git(root, &["fsck", "--strict"])?;
        for (name, work) in [("checkout", checkout), ("pull", pull), ("merge", merge)] {
            eprintln!("{name} {dirs} directories {work:?}");
            assert_eq!(work.tree_writes, if name == "merge" { 2 } else { 0 });
            assert!(work.tree_builds <= 2);
            assert!(work.odb_blob_reads <= 6, "{name} {work:?}");
            assert!(work.odb_commit_reads <= 16, "{name} {work:?}");
            assert!((1..=10).contains(&work.odb_tree_reads), "{name} {work:?}");
            if let Some(small) = previous.insert(name, work.odb_tree_reads) {
                assert!(
                    work.odb_tree_reads <= small + 1,
                    "{name} {small} -> {work:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn packed_subtree_refusals_preserve_index_and_head() -> Result {
    for hash in ["sha1", "sha256"] {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        git(
            root,
            &["init", "-b", "main", &format!("--object-format={hash}")],
        )?;
        for name in ["unchanged", "incoming"] {
            fs::create_dir(root.join(name))?;
            fs::write(root.join(name).join("file"), b"before\n")?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-m", "base"])?;
        git(root, &["branch", "base"])?;
        fs::write(root.join("incoming/file"), b"after\n")?;
        git(root, &["commit", "-am", "target"])?;
        git(root, &["checkout", "-q", "base"])?;
        git(root, &["repack", "-ad"])?;
        git(root, &["prune-packed"])?;
        let unchanged = root.join("unchanged/file");
        let refuse = |args: &[&str]| -> Result {
            let head = git(root, &["rev-parse", "HEAD"])?.stdout;
            let index = fs::read(root.join(".git/index"))?;
            let out = crate::support::rgit(root, args)?;
            assert!(!out.status.success(), "{args:?}");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                !stderr.contains("identity unknown"),
                "{args:?} failed for missing identity instead of worktree/object refusal: {stderr}"
            );
            assert_eq!(head, git(root, &["rev-parse", "HEAD"])?.stdout);
            assert_eq!(index, fs::read(root.join(".git/index"))?);
            Ok(())
        };
        // An equal size is not evidence of equal bytes: squash retains the
        // full-worktree check even outside the delta, and a clean two-head
        // merge checks overlapping paths in the delta without needing identity.
        fs::write(&unchanged, b"edited\n")?;
        refuse(&["merge", "--squash", "main"])?;
        assert_eq!(fs::read(&unchanged)?, b"edited\n");
        git(root, &["restore", "unchanged/file"])?;
        let incoming = root.join("incoming/file");
        fs::write(&incoming, b"edited\n")?;
        refuse(&["merge", "--no-ff", "--no-commit", "main"])?;
        assert_eq!(fs::read(&incoming)?, b"edited\n");
        git(root, &["restore", "incoming/file"])?;
        fs::write(&incoming, b"staged\n")?;
        git(root, &["add", "incoming/file"])?;
        refuse(&["checkout", "--detach", "main"])?;
        assert_eq!(fs::read(&incoming)?, b"staged\n");
        git(root, &["reset", "--hard", "HEAD"])?;
        #[cfg(unix)]
        {
            let id = String::from_utf8(git(root, &["rev-parse", "HEAD:unchanged"])?.stdout)?;
            let (fanout, name) = id.trim().split_at(2);
            let dir = root.join(".git/objects").join(fanout);
            fs::create_dir_all(&dir)?;
            std::os::unix::fs::symlink(&unchanged, dir.join(name))?;
            refuse(&["checkout", "--detach", "main"])?;
            fs::remove_file(dir.join(name))?;
        }
        measured(root, &["checkout", "--detach", "main"]);
        assert_eq!(fs::read(root.join("incoming/file"))?, b"after\n");
    }
    Ok(())
}
