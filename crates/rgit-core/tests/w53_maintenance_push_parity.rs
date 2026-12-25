//! PWR-993 [W53-3]: Core tests for PwrGit stale commit-graph GC parity,
//! `commit-graph write` (`--stdin-packs`, `--stdin-commits`, `--append`),
//! `repack` (`--max-pack-size`, `--keep-pack`, `--pack-kept-objects`),
//! scaling probes, and seeded model-based tests across SHA-1 and SHA-256.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use rgit_core::{
    maintenance::{CommitGraphOptions, GcOptions, Prune, RepackOptions, SplitStrategy},
    store::{hotpath_counters, reset_hotpath_counters},
};

use crate::common::{Result, git, git_command};

const HASHES: [&str; 2] = ["sha1", "sha256"];

fn init_repo(hash: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main", "--object-format", hash])?;
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "maintenance.auto", "false"])?;
    git(root, &["config", "core.fsync", "none"])?;
    fs::write(root.join("a.txt"), b"initial\n")?;
    git(root, &["add", "a.txt"])?;
    git(root, &["commit", "-qm", "c1"])?;
    Ok(dir)
}

fn pack_files_with_ext(root: &Path, ext: &str) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let dir = root.join(".git/objects/pack");
    if !dir.exists() {
        return Ok(out);
    }
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == ext) {
            out.push(path);
        }
    }
    out.sort_unstable();
    Ok(out)
}

fn git_stdout(root: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(git(root, args)?.stdout)?)
}

fn pack_object_ids(root: &Path, pack_path: &Path) -> Result<BTreeSet<String>> {
    let pack_str = pack_path.to_str().ok_or("non-UTF-8 pack path")?;
    let out = git_stdout(root, &["verify-pack", "-v", pack_str])?;
    let mut ids = BTreeSet::new();
    for line in out.lines() {
        let Some(first) = line.split_whitespace().next() else {
            continue;
        };
        if (first.len() == 40 || first.len() == 64) && first.bytes().all(|b| b.is_ascii_hexdigit())
        {
            ids.insert(first.to_owned());
        }
    }
    Ok(ids)
}

fn all_object_ids(root: &Path) -> Result<BTreeSet<String>> {
    let out = git_stdout(
        root,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ],
    )?;
    Ok(out.lines().map(str::to_owned).collect())
}

fn deterministic_incompressible(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed ^ 0x9e37_79b9_7f4a_7c15;
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        out.extend_from_slice(&z.to_le_bytes());
    }
    out.truncate(len);
    out
}

fn remove_loose(root: &Path, oid: &str) -> Result {
    let path = root.join(".git/objects").join(&oid[..2]).join(&oid[2..]);
    let mut perms = fs::metadata(&path)?.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    fs::set_permissions(&path, perms)?;
    fs::remove_file(&path)?;
    Ok(())
}

/// REQ-OBJ-995: `gc` fails cleanly with `unable to read <oid>` when a single
/// or split commit-graph names a pruned unreachable parent reachable from an
/// unexpired unreachable commit, matching C Git so recovery workflows trigger,
/// while `--no-prune`, `--prune=now`, and `core.commitGraph=false` succeed.
#[test]
fn stale_commit_graph_gc_recovery_parity_single_and_split() -> Result {
    for hash in HASHES {
        for split in [false, true] {
            let dir = init_repo(hash)?;
            let root = dir.path();

            git(root, &["checkout", "-qb", "tmp"])?;
            fs::write(root.join("a.txt"), b"c2\n")?;
            git(root, &["commit", "-qam", "c2"])?;
            let c2 = git_stdout(root, &["rev-parse", "HEAD"])?.trim().to_owned();
            fs::write(root.join("a.txt"), b"c3\n")?;
            git(root, &["commit", "-qam", "c3"])?;

            if split {
                git(
                    root,
                    &["commit-graph", "write", "--reachable", "--split=no-merge"],
                )?;
                fs::write(root.join("a.txt"), b"c4\n")?;
                git(root, &["commit", "-qam", "c4"])?;
                git(
                    root,
                    &["commit-graph", "write", "--reachable", "--split=no-merge"],
                )?;
            } else {
                git(root, &["commit-graph", "write", "--reachable"])?;
            }

            git(root, &["checkout", "-q", "main"])?;
            git(root, &["branch", "-D", "tmp"])?;
            git(root, &["reflog", "expire", "--expire=all", "--all"])?;
            remove_loose(root, &c2)?;

            let repo = rgit_core::maintenance::discover(root)?;
            // `verify_commit_graph` detects the missing commit.
            assert!(repo.verify_commit_graph().is_err(), "{hash} split={split}");

            // Default `gc` fails with `unable to read <c2>` without modifying the repo.
            let err = match repo.gc() {
                Err(error) => error,
                Ok(()) => return Err("gc must fail on stale commit-graph".into()),
            };
            let msg = err.to_string();
            assert!(
                msg.contains("unable to read") && msg.contains(&c2),
                "{hash} split={split}: unexpected gc error: {msg}"
            );

            // `gc --cruft` with default expiry also fails with `unable to read <c2>`.
            let err_cruft = match repo.gc_with_options(GcOptions {
                cruft: Some(true),
                ..Default::default()
            }) {
                Err(error) => error,
                Ok(()) => return Err("gc --cruft must fail on stale commit-graph".into()),
            };
            assert!(
                err_cruft.to_string().contains("unable to read"),
                "{hash} split={split}: {err_cruft}"
            );

            // Recovery via `commit-graph write --reachable` (or `--split=replace`) repairs cleanly.
            let recovery_opts = if split {
                CommitGraphOptions {
                    split: Some(SplitStrategy::Replace),
                    ..Default::default()
                }
            } else {
                CommitGraphOptions::default()
            };
            let outcome = repo.write_commit_graph_with(&recovery_opts)?;
            assert_eq!(outcome.commits, 1, "{hash} split={split}");
            assert_eq!(outcome.layers, 1, "{hash} split={split}");
            repo.verify_commit_graph()?;
            git(root, &["commit-graph", "verify"])?;
            repo.gc()?;
            git(root, &["fsck", "--strict"])?;
        }
    }

    // Verify exemptions matching C Git: `--no-prune`, `--prune=now`, `core.commitGraph=false`,
    // and cruft same-second expiration (`--cruft --prune=now`, `--cruft --cruft-expiration=now`).
    for mode in [
        "no-prune",
        "prune-now",
        "commit-graph-disabled",
        "cruft-prune-now",
        "cruft-expire-now",
    ] {
        let dir = init_repo("sha1")?;
        let root = dir.path();
        git(root, &["checkout", "-qb", "tmp"])?;
        fs::write(root.join("a.txt"), b"c2\n")?;
        git(root, &["commit", "-qam", "c2"])?;
        let c2 = git_stdout(root, &["rev-parse", "HEAD"])?.trim().to_owned();
        fs::write(root.join("a.txt"), b"c3\n")?;
        git(root, &["commit", "-qam", "c3"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;
        git(root, &["checkout", "-q", "main"])?;
        git(root, &["branch", "-D", "tmp"])?;
        git(root, &["reflog", "expire", "--expire=all", "--all"])?;
        remove_loose(root, &c2)?;

        if mode == "commit-graph-disabled" {
            git(root, &["config", "core.commitGraph", "false"])?;
        }
        let repo = rgit_core::maintenance::discover(root)?;
        let opts = match mode {
            "no-prune" => GcOptions {
                prune: Prune::No,
                ..Default::default()
            },
            "prune-now" => GcOptions {
                prune: Prune::Date(b"now"),
                ..Default::default()
            },
            "cruft-prune-now" => GcOptions {
                cruft: Some(true),
                prune: Prune::Date(b"now"),
                ..Default::default()
            },
            "cruft-expire-now" => GcOptions {
                cruft: Some(true),
                cruft_expiration: Some("now"),
                ..Default::default()
            },
            _ => GcOptions::default(),
        };
        repo.gc_with_options(opts)?;
        git(root, &["commit-graph", "verify"])?;
    }
    Ok(())
}

/// REQ-OBJ-996: `commit-graph write` supports `--stdin-packs`, `--stdin-commits`,
/// `--append`, and default all-packs mode across SHA-1 and SHA-256, `--split`,
/// and `--changed-paths`, matching `git commit-graph verify`.
#[test]
fn commit_graph_write_stdin_packs_commits_and_append_parity() -> Result {
    for hash in HASHES {
        let dir = init_repo(hash)?;
        let root = dir.path();
        let mut commits = vec![git_stdout(root, &["rev-parse", "HEAD"])?.trim().to_owned()];

        let mut first_pack_idx = None;
        for i in 1..=4 {
            fs::write(root.join(format!("f{i}.txt")), format!("v{i}\n"))?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", &format!("c{i}")])?;
            commits.push(git_stdout(root, &["rev-parse", "HEAD"])?.trim().to_owned());
            if i == 2 {
                git(root, &["repack", "-dq"])?;
                first_pack_idx = Some(
                    pack_files_with_ext(root, "idx")?
                        .pop()
                        .ok_or("missing first pack idx")?
                        .file_name()
                        .ok_or("missing first pack name")?
                        .as_encoded_bytes()
                        .to_vec(),
                );
            }
        }
        git(root, &["repack", "-dq"])?;

        // Also create an unreachable loose commit + annotated tag.
        git(root, &["checkout", "-qb", "side", &commits[0]])?;
        fs::write(root.join("side.txt"), b"side\n")?;
        git(root, &["add", "side.txt"])?;
        git(root, &["commit", "-qm", "side"])?;
        let side = git_stdout(root, &["rev-parse", "HEAD"])?.trim().to_owned();
        git(root, &["tag", "-a", "atag", "-m", "tagged", &commits[3]])?;
        let tag_oid = git_stdout(root, &["rev-parse", "atag"])?.trim().to_owned();
        let tree_oid = git_stdout(root, &["rev-parse", "HEAD^{tree}"])?
            .trim()
            .to_owned();
        git(root, &["checkout", "-q", "main"])?;
        git(root, &["branch", "-D", "side"])?;
        git(root, &["reflog", "expire", "--expire=all", "--all"])?;

        let idx_names: Vec<Vec<u8>> = pack_files_with_ext(root, "idx")?
            .into_iter()
            .map(|p| {
                p.file_name()
                    .map(|name| name.as_encoded_bytes().to_vec())
                    .ok_or_else(|| "missing idx file name".into())
            })
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(idx_names.len(), 2, "{hash}");

        let first_idx = first_pack_idx.ok_or("missing first pack idx")?;
        let second_idx = idx_names
            .iter()
            .find(|name| **name != first_idx)
            .ok_or("missing second pack idx")?
            .clone();

        let repo = rgit_core::maintenance::discover(root)?;

        // 1. `--stdin-packs` with first pack only (contains c0..c2 = 3 commits).
        let out1 = repo.write_commit_graph_from_packs(
            std::slice::from_ref(&first_idx),
            &CommitGraphOptions {
                changed_paths: true,
                ..Default::default()
            },
        )?;
        assert_eq!(out1.commits, 3, "{hash}: {out1:?}");
        repo.verify_commit_graph()?;
        git(root, &["commit-graph", "verify"])?;

        // 2. `--stdin-packs --append` adds second pack's commits while keeping first pack's.
        let out2 = repo.write_commit_graph_from_packs(
            &[second_idx],
            &CommitGraphOptions {
                append: true,
                changed_paths: true,
                ..Default::default()
            },
        )?;
        assert_eq!(out2.commits, commits.len(), "{hash}: {out2:?}");
        repo.verify_commit_graph()?;
        git(root, &["commit-graph", "verify"])?;

        // 3. Reject `.pack` name, missing `.idx`, and path traversal.
        let bad_pack = String::from_utf8_lossy(&idx_names[0])
            .replace(".idx", ".pack")
            .into_bytes();
        assert!(
            repo.write_commit_graph_from_packs(&[bad_pack], &CommitGraphOptions::default())
                .is_err()
        );
        assert!(
            repo.write_commit_graph_from_packs(
                &[b"../evil.idx".to_vec()],
                &CommitGraphOptions::default()
            )
            .is_err()
        );

        // 4. `--stdin-commits` with unreachable `side`, tree (ignored), and annotated tag (peeled).
        let out3 = repo.write_commit_graph_from_commits(
            &[
                side.as_bytes().to_vec(),
                tree_oid.as_bytes().to_vec(),
                tag_oid.as_bytes().to_vec(),
            ],
            &CommitGraphOptions::default(),
        )?;
        // Contains c0, side, c1, c2, c3 (5 commits; c4 excluded).
        assert_eq!(out3.commits, 5, "{hash}: {out3:?}");
        repo.verify_commit_graph()?;
        git(root, &["commit-graph", "verify"])?;

        // 5. `--stdin-commits --append --split=replace --changed-paths` adds c4 while retaining `side`.
        let out4 = repo.write_commit_graph_from_commits(
            &[commits[4].as_bytes().to_vec()],
            &CommitGraphOptions {
                append: true,
                changed_paths: true,
                split: Some(SplitStrategy::Replace),
                ..Default::default()
            },
        )?;
        assert_eq!(out4.commits, 6, "{hash}: {out4:?}");
        assert_eq!(out4.layers, 1, "{hash}: {out4:?}");
        repo.verify_commit_graph()?;
        git(root, &["commit-graph", "verify"])?;

        // 6. Invalid hex / abbreviated OID fails cleanly.
        assert!(
            repo.write_commit_graph_from_commits(
                &[commits[0].as_bytes()[..10].to_vec()],
                &CommitGraphOptions::default()
            )
            .is_err()
        );

        // 7. Malformed commit-graph-chain fails closed under `--split=replace --append`.
        let chain_path = root.join(".git/objects/info/commit-graphs/commit-graph-chain");
        let saved_chain = fs::read(&chain_path)?;
        fs::write(&chain_path, b"not-a-valid-hash\n")?;
        assert!(
            repo.write_commit_graph_from_commits(
                &[commits[4].as_bytes().to_vec()],
                &CommitGraphOptions {
                    append: true,
                    split: Some(SplitStrategy::Replace),
                    ..Default::default()
                },
            )
            .is_err(),
            "{hash}: --split=replace --append must fail closed on malformed chain"
        );
        fs::write(&chain_path, saved_chain)?;

        // 8. Default all-packs write succeeds and matches pack commits.
        let out5 = repo.write_commit_graph_all_packs(&CommitGraphOptions::default())?;
        assert_eq!(out5.commits, commits.len(), "{hash}: {out5:?}");
        repo.verify_commit_graph()?;
        git(root, &["commit-graph", "verify"])?;
    }
    Ok(())
}

/// REQ-OBJ-997: `commit-graph write --stdin-packs` skips inflating blobs/trees
/// (O(1) header check per non-commit object) and `repack --max-pack-size` scales
/// linearly in object count without quadratic work cliffs.
#[test]
fn commit_graph_and_repack_scaling_probes() -> Result {
    let mut cg_reads = Vec::new();
    for n in [10usize, 20, 40] {
        let dir = init_repo("sha1")?;
        let root = dir.path();
        for i in 0..n {
            // 4 distinct blobs per commit so blobs dominate the pack.
            for j in 0..4 {
                fs::write(
                    root.join(format!("b_{i}_{j}.txt")),
                    format!("blob payload {i}-{j} {}\n", "x".repeat(256)),
                )?;
            }
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", &format!("c{i}")])?;
        }
        git(root, &["repack", "-adq"])?;
        let idx = pack_files_with_ext(root, "idx")?
            .pop()
            .ok_or("missing idx pack")?
            .file_name()
            .ok_or("missing idx file name")?
            .as_encoded_bytes()
            .to_vec();
        let repo = rgit_core::maintenance::discover(root)?;
        reset_hotpath_counters();
        let out = repo.write_commit_graph_from_packs(&[idx], &CommitGraphOptions::default())?;
        let work = hotpath_counters();
        assert_eq!(out.commits, n + 1);
        // Header reads do not inflate blobs; pack_record_reads scales linearly with commits.
        assert!(
            work.pack_record_reads <= 2 * (n + 1),
            "n={n}: expected only commit reads, got {work:?}"
        );
        cg_reads.push(work.pack_record_reads);
    }
    // Verify linear growth ratio between n -> 2n -> 4n (ratio <= 2.5x per doubling).
    for pair in cg_reads.windows(2) {
        assert!(
            pair[1] * 2 <= pair[0] * 5 + 4,
            "non-linear cg scaling: {cg_reads:?}"
        );
    }

    // Controlled scaling probe for `repack --max-pack-size=1m` over n=2, 4, 8 × 700 KiB
    // packed blobs measuring deterministic `packed_objects` and `pack_record_reads` counters.
    let mut repack_work = Vec::new();
    for n in [2usize, 4, 8] {
        let dir = init_repo("sha1")?;
        let root = dir.path();
        for i in 0..n {
            fs::write(
                root.join(format!("big{i}.bin")),
                deterministic_incompressible(100 + i as u64, 700_000),
            )?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", &format!("big{i}")])?;
        }
        git(root, &["repack", "-adq"])?;
        let total_objects = all_object_ids(root)?.len();
        let repo = rgit_core::maintenance::discover(root)?;
        reset_hotpath_counters();
        repo.repack_with_kept(
            RepackOptions {
                all: true,
                delete: true,
                max_pack_size: Some(1024 * 1024),
                ..Default::default()
            },
            &[],
        )?;
        let work = hotpath_counters();
        let packs = pack_files_with_ext(root, "pack")?;
        assert!(
            packs.len() >= n,
            "n={n}: expected at least {n} split packs, got {}",
            packs.len()
        );
        for pack in &packs {
            let len = fs::metadata(pack)?.len();
            assert!(
                len <= 1024 * 1024,
                "split pack {} exceeded 1 MiB: {len}",
                pack.display()
            );
        }
        // Every object is packed exactly once and read from the source pack once.
        assert_eq!(
            work.packed_objects, total_objects,
            "n={n}: expected exact 1x object encoding, got {work:?}"
        );
        assert!(
            work.pack_record_reads <= 3 * total_objects,
            "n={n}: excessive pack_record_reads {work:?} for {total_objects} objects"
        );
        git(root, &["fsck", "--strict"])?;
        repack_work.push((total_objects, work.packed_objects, work.pack_record_reads));
    }
    for pair in repack_work.windows(2) {
        assert!(
            pair[1].1 * 2 <= pair[0].1 * 5,
            "non-linear packed_objects scaling: {repack_work:?}"
        );
        assert!(
            pair[1].2 * 2 <= pair[0].2 * 5,
            "non-linear pack_record_reads scaling: {repack_work:?}"
        );
    }
    Ok(())
}

/// Seeded SplitMix64 model-based test over `repack` with `--max-pack-size`,
/// `--keep-pack`, `.keep`, `--pack-kept-objects`, `-m`, `-b`, and `--cruft`
/// across SHA-1 and SHA-256, checked against an independent object-set model
/// and black-box `git fsck --strict`.
#[test]
fn repack_max_pack_size_and_keep_pack_mbt() -> Result {
    struct Rng(u64);
    impl Rng {
        fn next(&mut self, bound: usize) -> usize {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            ((z ^ (z >> 31)) % bound as u64) as usize
        }
    }

    let runs: u64 = std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(4);
    let base_seed: u64 = std::env::var("RGIT_MBT_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    for seed in base_seed..base_seed + runs {
        let mut rng = Rng(seed ^ 0x53a1_9930);
        let hash = HASHES[rng.next(2)];
        let dir = init_repo(hash)?;
        let root = dir.path();

        // Seed 3 commits with medium incompressible blobs so 1 MiB splits occur.
        for i in 0..3 {
            fs::write(
                root.join(format!("blob_{i}.bin")),
                deterministic_incompressible(seed * 100 + i as u64, 600_000),
            )?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", &format!("init-{i}")])?;
            if i == 1 {
                git(root, &["repack", "-dq"])?;
            }
        }
        git(root, &["repack", "-dq"])?;

        let mut model_objects = all_object_ids(root)?;
        for step in 0..6 {
            let existing_packs = pack_files_with_ext(root, "pack")?;
            let repo = rgit_core::maintenance::discover(root)?;
            match rng.next(5) {
                0 => {
                    // Add a new commit with another blob and update model.
                    let blob_name = format!("step_{step}.bin");
                    let size = if rng.next(2) == 0 { 550_000 } else { 1024 };
                    fs::write(
                        root.join(&blob_name),
                        deterministic_incompressible(seed * 1000 + step as u64, size),
                    )?;
                    git(root, &["add", &blob_name])?;
                    git(root, &["commit", "-qm", &format!("step-{step}")])?;
                    model_objects = all_object_ids(root)?;
                }
                1 => {
                    // Split repack with --max-pack-size=1m and optional MIDX+bitmap.
                    let write_midx = rng.next(2) == 0;
                    let write_bitmap = write_midx && rng.next(2) == 0;
                    repo.repack_with_kept(
                        RepackOptions {
                            all: true,
                            delete: true,
                            write_midx,
                            write_bitmap,
                            max_pack_size: Some(1024 * 1024),
                            ..Default::default()
                        },
                        &[],
                    )?;
                    for pack in pack_files_with_ext(root, "pack")? {
                        if pack.with_extension("keep").exists() {
                            continue;
                        }
                        let oids = pack_object_ids(root, &pack)?;
                        if oids.len() > 1 {
                            assert!(
                                fs::metadata(&pack)?.len() <= 1024 * 1024,
                                "seed={seed} step={step}: multi-object split pack > 1 MiB"
                            );
                        }
                    }
                }
                2 if !existing_packs.is_empty() => {
                    // --keep-pack preserves the selected pack intact with zero overlap.
                    let chosen = &existing_packs[rng.next(existing_packs.len())];
                    let chosen_name = chosen
                        .file_name()
                        .ok_or("missing pack file name")?
                        .as_encoded_bytes()
                        .to_vec();
                    let kept_oids = pack_object_ids(root, chosen)?;
                    repo.repack_with_kept(
                        RepackOptions {
                            all: true,
                            delete: true,
                            write_midx: rng.next(2) == 0,
                            ..Default::default()
                        },
                        &[chosen_name],
                    )?;
                    assert!(
                        chosen.exists(),
                        "seed={seed} step={step}: kept pack deleted"
                    );
                    for pack in pack_files_with_ext(root, "pack")? {
                        if pack != *chosen {
                            let other_oids = pack_object_ids(root, &pack)?;
                            // Non-kept new packs must not duplicate kept pack objects.
                            if !pack.with_extension("keep").exists() {
                                assert!(
                                    kept_oids.is_disjoint(&other_oids),
                                    "seed={seed} step={step}: --keep-pack objects duplicated"
                                );
                            }
                        }
                    }
                }
                3 if !existing_packs.is_empty() => {
                    // Mark a pack with `.keep` and toggle `--pack-kept-objects`.
                    let chosen = &existing_packs[rng.next(existing_packs.len())];
                    let keep_file = chosen.with_extension("keep");
                    if !keep_file.exists() {
                        fs::write(&keep_file, b"mbt keep\n")?;
                    }
                    let pack_kept = rng.next(2) == 0;
                    repo.repack_with_kept(
                        RepackOptions {
                            all: true,
                            delete: true,
                            pack_kept_objects: Some(pack_kept),
                            ..Default::default()
                        },
                        &[],
                    )?;
                    assert!(
                        chosen.exists(),
                        "seed={seed} step={step}: .keep pack deleted"
                    );
                }
                _ => {
                    // Plain repack -ad (or cruft repack) with optional split.
                    let use_cruft = rng.next(2) == 0;
                    let opts = RepackOptions {
                        all: true,
                        delete: true,
                        max_pack_size: (rng.next(2) == 0).then_some(1024 * 1024),
                        ..Default::default()
                    };
                    if use_cruft {
                        repo.repack_cruft_with_kept(opts, None, &[])?;
                    } else {
                        repo.repack_with_kept(opts, &[])?;
                    }
                }
            }

            // Independent model oracle + black-box C Git integrity oracle.
            assert_eq!(
                all_object_ids(root)?,
                model_objects,
                "seed={seed} step={step} ({hash}): object set diverged"
            );
            let fsck = git_command(root)
                .args(["fsck", "--strict", "--full"])
                .output()?;
            assert!(
                fsck.status.success(),
                "seed={seed} step={step} ({hash}): fsck failed: {}",
                String::from_utf8_lossy(&fsck.stderr)
            );
            if root.join(".git/objects/pack/multi-pack-index").exists() {
                git(root, &["multi-pack-index", "verify"])?;
            }
        }
    }
    Ok(())
}
