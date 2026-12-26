//! Layer 2 Post-Commit Audit Suite:
//! 1. `model-based-bug-hunt` (MBT): seeded `SplitMix64` multi-branch/merge/rename/copy/
//!    versioned-path/media generator verifying C Git `verify-pack -v` (`max_depth <= 40`,
//!    `HEAD` tree depth 0, `HEAD` blob depth <= 1, `HEAD~32` recent blob depth <= 2),
//!    `fsck --strict`, exact OID & content equality, and byte-identical determinism across
//!    `pack.threads=1` vs `pack.threads=4` (SHA-1 & SHA-256).
//! 2. `rgit-scaling-audit`: controlled `n / 2n / 4n` scaling probes verifying linear/subquadratic
//!    `packed_objects`, `pack_record_reads`, and `pack_file_reads`, plus strict adherence to
//!    tight `repack.plannerMemoryLimit` and `pack.windowMemory`.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
};

use rgit_core::{
    Repository,
    maintenance::RepackOptions,
    store::{
        hotpath_counters,
        odb::{odb_perf_counters, reset_odb_perf_counters},
        reset_hotpath_counters,
    },
};

use crate::common::{Result, fsck, git, git_command};

#[derive(Clone, Copy)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, bound: usize) -> usize {
        if bound <= 1 {
            0
        } else {
            (self.next_u64() as usize) % bound
        }
    }

    fn chance(&mut self, num: usize, den: usize) -> bool {
        self.range(den) < num
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &to)?;
        } else {
            fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

fn pack_dir_snapshot(root: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let mut entries = Vec::new();
    let dir = root.join(".git/objects/pack");
    if dir.exists() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with(".rgit-"),
                "leaked temporary entry in pack dir: {name}"
            );
            entries.push((name, fs::read(entry.path())?));
        }
    }
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

fn pack_files_with_ext(root: &Path, ext: &str) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let dir = root.join(".git/objects/pack");
    if dir.exists() {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == ext) {
                out.push(path);
            }
        }
    }
    out.sort_unstable();
    Ok(out)
}

fn all_object_sizes(root: &Path) -> Result<BTreeMap<String, String>> {
    let out = git(
        root,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname) %(objecttype) %(objectsize)",
        ],
    )?;
    let mut map = BTreeMap::new();
    for line in String::from_utf8(out.stdout)?.lines() {
        if let Some((oid, rest)) = line.split_once(' ') {
            map.insert(oid.to_owned(), rest.to_owned());
        }
    }
    Ok(map)
}

fn verify_pack_depths(root: &Path, idx: &Path) -> Result<BTreeMap<String, (String, u8)>> {
    let out = git(root, &["verify-pack", "-v", idx.to_str().ok_or("idx")?])?;
    let mut map = BTreeMap::new();
    for line in String::from_utf8(out.stdout)?.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 5 && matches!(cols[1], "commit" | "tree" | "blob" | "tag") {
            let depth = cols.get(5).and_then(|s| s.parse::<u8>().ok()).unwrap_or(0);
            map.insert(cols[0].to_owned(), (cols[1].to_owned(), depth));
        }
    }
    Ok(map)
}

fn run_fast_import(root: &Path, hash: &str, stream: &str) -> Result {
    git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "maintenance.auto", "false"])?;
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(stream.as_bytes());
    }
    let out = child.wait_with_output()?;
    assert!(
        out.status.success(),
        "fast-import failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

fn generate_random_history(rng: &mut SplitMix64, commit_count: usize) -> String {
    let mut stream = String::new();
    let num_branches = 2 + rng.range(3);
    let branches: Vec<String> = (0..num_branches)
        .map(|i| {
            if i == 0 {
                "refs/heads/main".to_owned()
            } else {
                format!("refs/heads/b{i}")
            }
        })
        .collect();
    let mut branch_started = vec![false; num_branches];
    let mut branch_last_mark: Vec<Option<usize>> = vec![None; num_branches];

    let templates: Vec<String> = (0..4)
        .map(|t| {
            (0..90)
                .map(|line| format!("tpl{t}-line-{line:03}-seed-{:08x}\n", rng.next_u64() as u32))
                .collect()
        })
        .collect();
    let shared_dup = format!("{}shared-duplicate-blob\n", templates[0]);
    let mut current_paths: Vec<String> = (0..8).map(|i| format!("src/mod_{i}.rs")).collect();

    for step in 0..commit_count {
        let b = if step < 3 { 0 } else { rng.range(num_branches) };
        let mark = step + 1;
        let ts = 1_700_000_000 + step * 45 + rng.range(20);
        let author_id = rng.range(3);

        stream.push_str(&format!(
            "commit {}\nmark :{mark}\nauthor Dev{author_id} <d{author_id}@example.org> {ts} +0000\ncommitter Dev{author_id} <d{author_id}@example.org> {ts} +0000\ndata 8\ncmt{step:05}\n",
            branches[b]
        ));

        if !branch_started[b] {
            if b > 0
                && let Some(base_mark) = branch_last_mark[0]
            {
                stream.push_str(&format!("from :{base_mark}\n"));
            }
            branch_started[b] = true;
        } else if rng.chance(1, 7) {
            // Merge another already-started branch occasionally.
            let other = rng.range(num_branches);
            if other != b
                && let Some(om) = branch_last_mark[other]
            {
                stream.push_str(&format!("merge :{om}\n"));
            }
        }
        branch_last_mark[b] = Some(mark);

        // Mutate 1..=3 files.
        let edits = 1 + rng.range(3);
        for _ in 0..edits {
            let slot = rng.range(current_paths.len());
            let tpl = &templates[slot % templates.len()];
            let mut body = tpl.clone();
            let splice = format!(
                "step={step} slot={slot} rand={:08x}\n",
                rng.next_u64() as u32
            );
            body.push_str(&splice);
            let mode = if rng.chance(1, 5) { "100755" } else { "100644" };
            let path = &current_paths[slot];
            stream.push_str(&format!(
                "M {mode} inline {path}\ndata {}\n{body}\n",
                body.len()
            ));
        }

        // Occasionally rename a file path (tests Stage 4 cross-path delta discovery).
        if step > 4 && rng.chance(1, 10) {
            let slot = rng.range(current_paths.len());
            let old_path = current_paths[slot].clone();
            let new_path = format!("moved/dir_{}/mod_{slot}.rs", step % 4);
            stream.push_str(&format!("D {old_path}\n"));
            let body = format!("{}renamed-at-{step}\n", templates[slot % templates.len()]);
            stream.push_str(&format!(
                "M 100644 inline {new_path}\ndata {}\n{body}\n",
                body.len()
            ));
            current_paths[slot] = new_path;
        }

        // Occasionally add a versioned directory manifest (tests Tier 2 version normalization).
        if rng.chance(1, 6) {
            let vbody = format!("{}version=2.{step}.0\n", templates[1]);
            stream.push_str(&format!(
                "M 100644 inline packages/v2.{step}.0/pkg.yaml\ndata {}\n{vbody}\n",
                vbody.len()
            ));
        }

        // Occasionally place an identical blob at two distinct paths (tests deterministic tie-break).
        if step == 0 || rng.chance(1, 12) {
            stream.push_str(&format!(
                "M 100644 inline dup/alpha_{step}.txt\ndata {}\n{shared_dup}\n",
                shared_dup.len()
            ));
            stream.push_str(&format!(
                "M 100644 inline dup/omega_{step}.txt\ndata {}\n{shared_dup}\n",
                shared_dup.len()
            ));
        }

        // Occasionally add a symlink and a pre-compressed `.png` media file.
        if step == 1 {
            let link = b"src/mod_0.rs";
            stream.push_str(&format!(
                "M 120000 inline link.rs\ndata {}\n{}\n",
                link.len(),
                std::str::from_utf8(link).unwrap_or("src/mod_0.rs")
            ));
            let png = format!(
                "PNGFAKEHEADER{:016x}{:016x}",
                rng.next_u64(),
                rng.next_u64()
            );
            stream.push_str(&format!(
                "M 100644 inline media/logo.png\ndata {}\n{png}\n",
                png.len()
            ));
        }
    }

    // Add an annotated tag pointing at HEAD of main.
    if let Some(main_tip) = branch_last_mark[0] {
        stream.push_str(&format!(
            "tag v1.0\nfrom :{main_tip}\ntagger Dev0 <d0@example.org> 1700099999 +0000\ndata 8\nrelease\n"
        ));
    }
    stream
}

fn run_mbt_seed(seed: u64) -> Result {
    let mut rng = SplitMix64(seed ^ 0xa5a5_5a5a_1234_5678);
    let hash = if rng.chance(1, 2) { "sha1" } else { "sha256" };
    // Occasionally exceed 128 commits to exercise parallel Stage 1b as well as Stage 3/4.
    let commit_count = if rng.chance(1, 3) {
        136 + rng.range(24)
    } else {
        36 + rng.range(36)
    };
    let tight_mem = rng.chance(1, 2);
    let use_split = rng.chance(1, 4);
    let stream = generate_random_history(&mut rng, commit_count);

    let base = tempfile::tempdir()?;
    run_fast_import(base.path(), hash, &stream)?;
    // Add one loose commit on top so both packed and loose inputs are mixed.
    fs::write(base.path().join("loose_tail.txt"), format!("seed={seed}\n"))?;
    git(base.path(), &["add", "loose_tail.txt"])?;
    git(base.path(), &["commit", "-qm", "loose tail"])?;

    let expected_objects = all_object_sizes(base.path())?;

    let d1 = tempfile::tempdir()?;
    let d4 = tempfile::tempdir()?;
    copy_dir_recursive(base.path(), d1.path())?;
    copy_dir_recursive(base.path(), d4.path())?;

    for (dir, threads) in [(d1.path(), "1"), (d4.path(), "4")] {
        git(dir, &["config", "pack.threads", threads])?;
        if tight_mem {
            git(dir, &["config", "repack.plannerMemoryLimit", "2m"])?;
            git(dir, &["config", "pack.windowMemory", "256k"])?;
        }
    }

    let opts = RepackOptions {
        all: true,
        delete: true,
        no_reuse_delta: true,
        max_pack_size: use_split.then_some(1024 * 1024),
        ..Default::default()
    };
    Repository::discover(d1.path())?.repack(opts)?;
    Repository::discover(d4.path())?.repack(opts)?;

    // 1. Byte-identical determinism across thread counts (`threads=1` == `threads=4`).
    let snap1 = pack_dir_snapshot(d1.path())?;
    let snap4 = pack_dir_snapshot(d4.path())?;
    assert_eq!(
        snap1, snap4,
        "seed={seed} ({hash}, commits={commit_count}, tight_mem={tight_mem}, split={use_split}): threads=1 != threads=4"
    );

    // 2. C Git `fsck --strict`, exact OID+type+size oracle, and `verify-pack -v` depth checks.
    fsck(d1.path())?;
    let after_objects = all_object_sizes(d1.path())?;
    assert_eq!(
        expected_objects, after_objects,
        "seed={seed} ({hash}): object inventory mismatch after repack"
    );

    let mut all_depths: BTreeMap<String, (String, u8)> = BTreeMap::new();
    let idxs = pack_files_with_ext(d1.path(), "idx")?;
    assert!(!idxs.is_empty(), "seed={seed}: no .idx generated");
    for idx in &idxs {
        let depths = verify_pack_depths(d1.path(), idx)?;
        for (oid, (kind, depth)) in depths {
            assert!(
                depth <= 40,
                "seed={seed} ({hash}): object {oid} ({kind}) exceeded max depth 40: {depth}"
            );
            all_depths.insert(oid, (kind, depth));
        }
    }
    assert_eq!(
        all_depths.len(),
        expected_objects.len(),
        "seed={seed}: verify-pack count mismatch"
    );

    // HEAD tree depth == 0, HEAD blob depth <= 1.
    let head_root_tree = String::from_utf8(git(d1.path(), &["rev-parse", "HEAD^{tree}"])?.stdout)?
        .trim()
        .to_owned();
    assert_eq!(
        all_depths.get(&head_root_tree).map(|&(_, d)| d),
        Some(0),
        "seed={seed}: HEAD root tree depth != 0"
    );
    let ls_tree = String::from_utf8(git(d1.path(), &["ls-tree", "-r", "-t", "HEAD"])?.stdout)?;
    for line in ls_tree.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 3
            && let Some((_, d)) = all_depths.get(cols[2])
        {
            if cols[1] == "tree" {
                assert_eq!(*d, 0, "seed={seed}: HEAD subtree {} depth={d}", cols[2]);
            } else if cols[1] == "blob" {
                assert!(*d <= 1, "seed={seed}: HEAD blob {} depth={d}", cols[2]);
            }
        }
    }

    // Recent `HEAD..HEAD~31` first-parent regular blobs have depth <= 2.
    let recent_out = String::from_utf8(
        git(
            d1.path(),
            &["rev-list", "--first-parent", "-n", "32", "HEAD"],
        )?
        .stdout,
    )?;
    let recent: Vec<&str> = recent_out.lines().collect();
    for pair in recent.windows(2) {
        let diff = String::from_utf8(
            git(
                d1.path(),
                &["diff-tree", "-r", "--raw", "--no-abbrev", pair[1], pair[0]],
            )?
            .stdout,
        )?;
        for line in diff.lines() {
            if !line.starts_with(':') {
                continue;
            }
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() >= 4 {
                if matches!(&cols[0][1..], "100644" | "100755")
                    && let Some((_, d)) = all_depths.get(cols[2])
                {
                    assert!(
                        *d <= 2,
                        "seed={seed}: recent old blob {} depth={d}",
                        cols[2]
                    );
                }
                if matches!(cols[1], "100644" | "100755")
                    && let Some((_, d)) = all_depths.get(cols[3])
                {
                    assert!(
                        *d <= 2,
                        "seed={seed}: recent new blob {} depth={d}",
                        cols[3]
                    );
                }
            }
        }
    }
    Ok(())
}

#[test]
fn mbt_seeded_hierarchical_repack_oracle_and_thread_determinism() -> Result {
    let runs: u64 = std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(6);
    for seed in 1..=runs {
        run_mbt_seed(seed)?;
    }
    Ok(())
}

#[test]
fn scaling_repack_n_2n_4n_linear_work_and_memory_cap_adherence() -> Result {
    // Controlled n / 2n / 4n scaling probe (rgit-scaling-audit):
    // Verify `repack -a -d -f` scales linearly (not quadratically) in object count
    // for `packed_objects`, `pack_record_reads`, and `pack_file_reads`, and remains
    // deterministic and bounded under tight `repack.plannerMemoryLimit` + `pack.windowMemory`.
    let scales = [40usize, 80, 160];
    let mut records_per_scale = Vec::new();
    let mut file_reads_per_scale = Vec::new();
    let mut objects_per_scale = Vec::new();

    let template: String = (0..60)
        .map(|line| format!("scaling-probe-line-{line:03}-abcdefghij\n"))
        .collect();

    for &n_commits in &scales {
        let mut stream = String::new();
        for c in 0..n_commits {
            stream.push_str(&format!(
                "commit refs/heads/main\ncommitter Scale <s@example.org> {} +0000\ndata 6\ns{c:05}\n",
                1_700_000_000 + c * 60
            ));
            let file_idx = c % 10;
            let body = format!("{template}file={file_idx} rev={c}\n");
            stream.push_str(&format!(
                "M 100644 inline dir/f{file_idx:02}.txt\ndata {}\n{body}\n",
                body.len()
            ));
        }
        let dir = tempfile::tempdir()?;
        run_fast_import(dir.path(), "sha1", &stream)?;
        git(dir.path(), &["config", "pack.threads", "1"])?;
        git(dir.path(), &["config", "repack.plannerMemoryLimit", "4m"])?;
        git(dir.path(), &["config", "pack.windowMemory", "512k"])?;

        let oids: BTreeSet<String> = all_object_sizes(dir.path())?.into_keys().collect();
        let obj_count = oids.len();

        let repo = Repository::discover(dir.path())?;
        reset_hotpath_counters();
        reset_odb_perf_counters();
        repo.repack(RepackOptions {
            all: true,
            delete: true,
            no_reuse_delta: true,
            ..Default::default()
        })?;
        let work = hotpath_counters();
        let perf = odb_perf_counters();
        fsck(dir.path())?;

        // Exact 1x emitted objects (zero duplicate emissions).
        assert_eq!(
            work.packed_objects, obj_count,
            "scale={n_commits}: packed_objects ({}) != object count ({obj_count})",
            work.packed_objects
        );
        objects_per_scale.push(obj_count);
        records_per_scale.push(work.pack_record_reads);
        file_reads_per_scale.push(perf.pack_file_reads + perf.pack_window_fills);
    }

    // 4x scale ratio: O(n) -> ~4x, O(n log n) -> ~5x, O(n^2) -> ~16x!
    let rec_ratio = records_per_scale[2] as f64 / (records_per_scale[0].max(1) as f64);
    assert!(
        rec_ratio <= 6.5,
        "quadratic pack_record_reads cliff detected across n/2n/4n: objects={objects_per_scale:?}, records={records_per_scale:?}, ratio={rec_ratio:.2}x"
    );
    let file_ratio = file_reads_per_scale[2] as f64 / (file_reads_per_scale[0].max(1) as f64);
    assert!(
        file_ratio <= 7.0,
        "quadratic pack_file_reads cliff detected across n/2n/4n: objects={objects_per_scale:?}, file_reads={file_reads_per_scale:?}, ratio={file_ratio:.2}x"
    );
    Ok(())
}

#[test]
fn incremental_loose_repack_skips_untouched_large_pack_scan() -> Result {
    // Build a >1.5 MiB base pack (above Pack::open's 1 MiB whole-pack preload threshold)
    // with >300 packed objects, then add loose commits in two sizes (<64 and >64 objects)
    // and verify incremental `repack` never scans the untouched base packfile windows.
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let mut rng = SplitMix64(0x736f_6d65_7073_6575);
    let mut stream = String::new();
    for c in 0..120usize {
        stream.push_str(&format!(
            "commit refs/heads/main\ncommitter Base <b@example.org> {} +0000\ndata 6\nb{c:05}\n",
            1_700_000_000 + c * 30
        ));
        // 16 KiB pseudo-random hex payload per commit (~1.6 MiB compressed base pack).
        let mut body = String::with_capacity(16 * 1024);
        for _ in 0..1024 {
            body.push_str(&format!("{:016x}", rng.next_u64()));
        }
        stream.push_str(&format!(
            "M 100644 inline dir/base_{c:03}.bin\ndata {}\n{body}\n",
            body.len()
        ));
    }
    run_fast_import(root, "sha1", &stream)?;
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "maintenance.auto", "false"])?;
    git(root, &["repack", "-a", "-d", "-q"])?;
    let base_pack = pack_files_with_ext(root, "pack")?
        .into_iter()
        .next()
        .ok_or("missing base pack")?;
    let base_pack_len = fs::metadata(&base_pack)?.len();
    assert!(
        base_pack_len > 1024 * 1024,
        "expected >1 MiB base pack, got {base_pack_len}"
    );

    let template: String = (0..40)
        .map(|i| format!("loose-batch-line-{i:03}-content-block\n"))
        .collect();
    let mut expected_packs = 1usize;
    for (label, loose_commits, no_reuse_delta) in [
        ("small-loose (<64 objs, -f)", 8usize, true),
        ("medium-loose (>64 objs, -f)", 30usize, true),
        ("medium-loose (>64 objs, default)", 30usize, false),
    ] {
        let repo = Repository::discover(root)?;
        let sig = rgit_core::write::Signature {
            name: b"Loose".to_vec(),
            email: b"loose@example.invalid".to_vec(),
            seconds: 1_710_000_000 + expected_packs as i64 * 1000,
            offset_minutes: 0,
        };
        let tip_hex = String::from_utf8(git(root, &["rev-parse", "refs/heads/main"])?.stdout)?;
        let mut tip = rgit_core::ObjectId::from_hex(tip_hex.trim().as_bytes())?;
        for step in 0..loose_commits {
            let body = format!("{template}loose batch {expected_packs} step {step}\n");
            let blob = repo.write_blob(body.as_bytes())?;
            let tree = repo.mktree(
                format!("100644 blob {blob}\tloose_{step:02}.txt\n").as_bytes(),
                false,
                false,
            )?;
            let req = rgit_core::write::CommitRequest {
                message: format!("loose {expected_packs}-{step}\n").into_bytes(),
                author: sig.clone(),
                committer: sig.clone(),
                allow_empty: false,
            };
            tip = repo.commit_tree(tree, &[tip], &req)?;
        }
        repo.update_ref(&rgit_core::write::RefUpdate {
            name: b"refs/heads/main".to_vec(),
            new: tip,
            expected: rgit_core::write::RefExpectation::Any,
            log: None,
        })?;

        reset_hotpath_counters();
        reset_odb_perf_counters();
        Repository::discover(root)?.repack(RepackOptions {
            all: false,
            delete: false,
            no_reuse_delta,
            ..Default::default()
        })?;
        let work = hotpath_counters();
        let perf = odb_perf_counters();
        expected_packs += 1;

        // Under `-f` (`Inputs::read_checked_trailers`), existing packs are only trailer-checked
        // (zero record decodes). Any `classify_packed_kinds` scan over the untouched base pack
        // would register hundreds of `pack_window_hits`. Under default `no_reuse_delta=false`,
        // `Inputs::read` runs upfront `pack_inventory(true)` verification over existing packs
        // before `PlannedPack::build`, so exact zero-scan verification for `classify_packed_kinds`
        // is also asserted directly in `store::odb::tests::classify_packed_kinds_skips_untouched_packs_and_classifies_full_pack`.
        if no_reuse_delta {
            assert_eq!(
                perf.pack_window_hits, 0,
                "{label}: classify_packed_kinds unexpectedly scanned existing pack records ({perf:?})"
            );
            assert_eq!(
                work.pack_record_reads, 0,
                "{label}: incremental loose repack unexpectedly read existing pack records ({work:?})"
            );
        }
        assert_eq!(
            pack_files_with_ext(root, "pack")?.len(),
            expected_packs,
            "{label}: expected {expected_packs} packs"
        );
        // Clean up loose objects so the next batch starts with a fresh loose set.
        git(root, &["prune-packed"])?;
        fsck(root)?;
    }
    Ok(())
}
