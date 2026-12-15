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
