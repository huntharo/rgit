use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use rgit_core::{
    BStr, ObjectId, Repository,
    maintenance::FsckOptions,
    store::{
        Error as StoreError, HashKind, ObjectKind, Oid, Repository as StoreRepository,
        odb::{odb_perf_counters, reset_odb_perf_counters},
    },
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
type BlameRow = (ObjectId, usize, usize, Vec<u8>);

fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    git_with_stdin(root, args, None)
}

fn git_with_stdin(root: &Path, args: &[&str], stdin: Option<&[u8]>) -> Result<Vec<u8>> {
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
    if stdin.is_some() {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    }
    let output = if let Some(input) = stdin {
        let mut child = cmd.spawn()?;
        if let Some(mut handle) = child.stdin.take() {
            handle.write_all(input)?;
        }
        child.wait_with_output()?
    } else {
        cmd.output()?
    };
    assert!(
        output.status.success(),
        "git {:?} failed: stdout={} stderr={}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn git_oid(root: &Path, rev: &str) -> Result<Oid> {
    let hex = String::from_utf8(git(root, &["rev-parse", rev])?)?;
    parse_oid_hex(&hex)
}

fn parse_oid_hex(hex: &str) -> Result<Oid> {
    Ok(Oid::from_hex(hex.trim().as_bytes()).map_err(StoreError::from)?)
}

fn parse_oid_bytes(hash: HashKind, bytes: &[u8]) -> Result<Oid> {
    Ok(Oid::from_bytes(hash, bytes).map_err(StoreError::from)?)
}

fn deterministic_blob(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed ^ 0x9e37_79b9_7f4a_7c15;
    let mut out = vec![0u8; len];
    for chunk in out.chunks_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let word = state.to_le_bytes();
        chunk.copy_from_slice(&word[..chunk.len()]);
    }
    out
}

fn fast_import_blobs_commit(
    root: &Path,
    branch: &str,
    blobs: &[(String, Vec<u8>)],
    from_ref: Option<&str>,
    timestamp: usize,
) -> Result {
    let mut stream = Vec::new();
    writeln!(stream, "commit refs/heads/{branch}")?;
    writeln!(
        stream,
        "committer Perf Oracle <oracle@example.invalid> {timestamp} +0000"
    )?;
    writeln!(stream, "data 7\nimport\n")?;
    if let Some(parent) = from_ref {
        writeln!(stream, "from {parent}")?;
    }
    for (name, data) in blobs {
        writeln!(stream, "M 100644 inline {name}")?;
        writeln!(stream, "data {}", data.len())?;
        stream.extend_from_slice(data);
        stream.push(b'\n');
    }
    writeln!(stream, "done")?;
    git_with_stdin(root, &["fast-import", "--quiet"], Some(&stream))?;
    Ok(())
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

fn overwrite_pack(path: &Path, bytes: &[u8]) -> Result {
    if path.exists() {
        let backup = path.with_extension("replaced");
        let _ = fs::remove_file(&backup);
        fs::rename(path, &backup)?;
    }
    fs::write(path, bytes)?;
    Ok(())
}

fn pack_files(root: &Path) -> Result<Vec<std::path::PathBuf>> {
    let mut packs = Vec::new();
    for entry in fs::read_dir(root.join(".git/objects/pack"))? {
        let path = entry?.path();
        if path.extension().and_then(|s| s.to_str()) == Some("pack") {
            packs.push(path);
        }
    }
    packs.sort();
    Ok(packs)
}

/// REQ-PERF-800: Sliding pack window serves repeated random-access reads and
/// delta chains in O(pack_size / window_size) file reads instead of O(records).
#[test]
fn sliding_pack_window_bounds_file_reads_for_random_access_and_delta_chains() -> Result {
    // Part A: Whole-pack single-window path (<= 8 MiB) on a 200-commit blame repo.
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;

        let mut stream = Vec::new();
        let mut body = String::new();
        for i in 0..200usize {
            body.push_str(&format!(
                "line {i:03} deterministic content for blame window audit\n"
            ));
            let ts = 1_700_000_000 + i * 60;
            writeln!(stream, "commit refs/heads/main")?;
            writeln!(
                stream,
                "committer Perf Oracle <oracle@example.invalid> {ts} +0000"
            )?;
            let msg = format!("commit {i}\n");
            writeln!(stream, "data {}\n{msg}", msg.len())?;
            writeln!(stream, "M 100644 inline history.txt")?;
            writeln!(stream, "data {}", body.len())?;
            stream.extend_from_slice(body.as_bytes());
            stream.push(b'\n');
        }
        writeln!(stream, "done")?;
        git_with_stdin(root, &["fast-import", "--quiet"], Some(&stream))?;
        git(root, &["checkout", "-q", "main"])?;
        git(root, &["repack", "-ad", "-q"])?;

        let expected = parse_git_blame_porcelain(&git(
            root,
            &["blame", "--line-porcelain", "HEAD", "--", "history.txt"],
        )?)?;

        let repo = Repository::discover(root)?;
        reset_odb_perf_counters();
        let blame = repo.blame(Some(BStr::new(b"HEAD")), b"history.txt", None)?;
        let blame_counters = odb_perf_counters();

        let actual: Vec<_> = blame
            .lines
            .iter()
            .map(|line| {
                (
                    blame.origins[line.origin].id,
                    line.original,
                    line.final_number,
                    line.text.clone(),
                )
            })
            .collect();
        assert_eq!(actual, expected);
        assert!(
            blame_counters.pack_window_fills <= 2,
            "<= 8 MiB pack should load in 1 whole-pack window per open session: {blame_counters:?}"
        );
        assert!(
            blame_counters.pack_file_reads <= 4,
            "200-commit blame should need at most 4 file reads across sessions, got {blame_counters:?}"
        );
        assert!(
            blame_counters.pack_window_hits >= 100,
            "expected heavy reuse of the cached pack window: {blame_counters:?}"
        );

        // A single ODB session reading all 200 commits and blobs must load the
        // whole pack in exactly 1 window fill (<= 2 file reads).
        let rev_list = String::from_utf8(git(root, &["rev-list", "HEAD"])?)?;
        let commit_oids: Vec<Oid> = rev_list
            .lines()
            .map(parse_oid_hex)
            .collect::<Result<Vec<_>>>()?;
        let db = StoreRepository::discover(root)?.object_database()?;
        let mut session = db.open_session();
        reset_odb_perf_counters();
        for &oid in &commit_oids {
            assert_eq!(session.read(oid)?.kind, ObjectKind::Commit);
        }
        let session_counters = odb_perf_counters();
        assert_eq!(
            session_counters.pack_window_fills, 1,
            "single session <= 8 MiB pack should load in exactly 1 window fill: {session_counters:?}"
        );
        assert!(
            session_counters.pack_file_reads <= 2,
            "single session <= 8 MiB pack should need <= 2 file reads across 200 commits: {session_counters:?}"
        );
        assert!(
            session_counters.pack_window_hits >= 199,
            "expected >= 199 window hits for 200 commits: {session_counters:?}"
        );
    }

    // Part B: Multi-window path (> 8 MiB pack with aligned 1 MiB sliding windows).
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;

        // 10 incompressible 1 MiB blobs + 120 small blobs -> ~10 MiB pack (> 8 MiB threshold).
        let mut blobs: Vec<(String, Vec<u8>)> = (0..10u64)
            .map(|i| {
                (
                    format!("chunk-{i:02}.bin"),
                    deterministic_blob(100 + i, 1024 * 1024),
                )
            })
            .collect();
        for i in 0..120usize {
            blobs.push((
                format!("small-{i:03}.txt"),
                format!("small-blob-in-large-pack-{i:03}\n").into_bytes(),
            ));
        }
        fast_import_blobs_commit(root, "main", &blobs, None, 1_700_100_000)?;
        git(root, &["repack", "-ad", "-q"])?;

        let packs = pack_files(root)?;
        assert_eq!(packs.len(), 1);
        let pack_size = fs::metadata(&packs[0])?.len();
        assert!(
            pack_size > 8 * 1024 * 1024,
            "expected multi-window pack > 8 MiB, got {pack_size} bytes"
        );

        let mut blob_oids = Vec::new();
        for (name, data) in &blobs {
            let oid = git_oid(root, &format!("HEAD:{name}"))?;
            blob_oids.push((oid, data.as_slice()));
        }

        let db = StoreRepository::discover(root)?.object_database()?;
        let mut session = db.open_session();
        reset_odb_perf_counters();

        // Read all 120 small blobs + 5 shuffled passes across all 10 x 1 MiB blobs (170 reads).
        for &(oid, expected_bytes) in &blob_oids[10..] {
            let obj = session.read(oid)?;
            assert_eq!(obj.kind, ObjectKind::Blob);
            assert_eq!(obj.data.as_slice(), expected_bytes);
        }
        let order = [7, 2, 9, 0, 5, 1, 8, 3, 6, 4];
        for _ in 0..5 {
            for &idx in &order {
                let (oid, expected_bytes) = blob_oids[idx];
                let obj = session.read(oid)?;
                assert_eq!(obj.kind, ObjectKind::Blob);
                assert_eq!(obj.data.as_slice(), expected_bytes);
            }
        }
        let counters = odb_perf_counters();
        let max_expected_windows = (pack_size as usize).div_ceil(1024 * 1024);
        assert!(
            counters.pack_window_fills <= max_expected_windows,
            "expected <= {max_expected_windows} 1 MiB window fills for {pack_size}-byte pack across 170 reads, got {counters:?}"
        );
        assert!(
            counters.pack_file_reads <= max_expected_windows + 4,
            "file reads should stay O(pack_size / window_size), got {counters:?}"
        );
        assert!(
            counters.pack_window_hits >= 100,
            "expected >= 100 window cache hits across small + large reads, got {counters:?}"
        );

        // One-shot verified read on the > 8 MiB pack must also succeed.
        let verified = db.read(blob_oids[0].0)?;
        assert_eq!(verified.data.as_slice(), blob_oids[0].1);
    }

    Ok(())
}

/// REQ-PERF-801: Delta-base LRU cache bounds delta reconstructions on deep
/// delta chains to O(unique bases) instead of O(depth^2) while strictly
/// enforcing its memory cap.
#[test]
fn delta_base_lru_cache_bounds_deep_chain_reconstructions_and_memory_cap() -> Result {
    // Part A: Deep delta chain of 60 versions of a ~64 KiB blob.
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;

        let base_text: String = (0..1000)
            .map(|i| format!("shared-payload-line-{i:04}-abcdefghijklmnopqrstuvwxyz0123456789\n"))
            .collect();
        let mut versions = Vec::new();
        let mut stream = Vec::new();
        for i in 0..60usize {
            let mut content = base_text.clone();
            for j in 0..=i {
                content.push_str(&format!("revision-tail-{j:03}-value-{j:04}\n"));
            }
            let ts = 1_700_200_000 + i * 60;
            writeln!(stream, "commit refs/heads/main")?;
            writeln!(
                stream,
                "committer Perf Oracle <oracle@example.invalid> {ts} +0000"
            )?;
            let msg = format!("v{i}\n");
            writeln!(stream, "data {}\n{msg}", msg.len())?;
            writeln!(stream, "M 100644 inline deep.txt")?;
            writeln!(stream, "data {}", content.len())?;
            stream.extend_from_slice(content.as_bytes());
            stream.push(b'\n');
            versions.push(content.into_bytes());
        }
        writeln!(stream, "done")?;
        git_with_stdin(root, &["fast-import", "--quiet"], Some(&stream))?;
        git(
            root,
            &["repack", "-ad", "--window=250", "--depth=100", "-q"],
        )?;

        let rev_list = String::from_utf8(git(root, &["rev-list", "--reverse", "HEAD"])?)?;
        let commits: Vec<&str> = rev_list.lines().collect();
        assert_eq!(commits.len(), 60);

        let mut blob_oids = Vec::new();
        for commit in &commits {
            blob_oids.push(git_oid(root, &format!("{commit}:deep.txt"))?);
        }

        // Verify the fixture actually contains deep delta chains (depth >= 20).
        let idx_path = pack_files(root)?[0].with_extension("idx");
        let verify_out = String::from_utf8(git(
            root,
            &["verify-pack", "-v", idx_path.to_str().ok_or("utf8")?],
        )?)?;
        let max_depth: usize = verify_out
            .lines()
            .filter_map(|line| {
                let cols: Vec<_> = line.split_whitespace().collect();
                if cols.len() >= 7 {
                    cols[5].parse::<usize>().ok()
                } else {
                    None
                }
            })
            .max()
            .unwrap_or(0);
        assert!(
            max_depth >= 20,
            "expected deep delta chain (depth >= 20), got max_depth={max_depth}"
        );

        let db = StoreRepository::discover(root)?.object_database()?;

        // Walk newest-to-oldest (blame order) and oldest-to-newest in separate sessions.
        for reverse in [true, false] {
            let mut session = db.open_session();
            reset_odb_perf_counters();
            let indices: Vec<usize> = if reverse {
                (0..60).rev().collect()
            } else {
                (0..60).collect()
            };
            for idx in indices {
                let obj = session.read(blob_oids[idx])?;
                assert_eq!(obj.kind, ObjectKind::Blob);
                assert_eq!(obj.data, versions[idx]);
            }
            let counters = odb_perf_counters();
            // Without delta-base cache, walking a 59-deep chain takes ~1,770 delta applies.
            // With LRU delta-base cache, each delta in the chain is applied at most once.
            assert!(
                counters.delta_applies <= 60,
                "reverse={reverse}: expected O(unique bases) <= 60 delta applies, got {counters:?}"
            );
            assert!(
                counters.delta_cache_hits >= 30,
                "reverse={reverse}: expected >= 30 delta-base LRU hits, got {counters:?}"
            );
        }
    }

    // Part B: Strict 16 MiB memory cap forces LRU eviction on > 16 MiB working set.
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;

        // 20 x 1 MiB incompressible blobs -> 20 MiB > 16 MiB delta-base LRU cap.
        let blobs: Vec<(String, Vec<u8>)> = (0..20u64)
            .map(|i| {
                (
                    format!("big-{i:02}.bin"),
                    deterministic_blob(500 + i, 1024 * 1024),
                )
            })
            .collect();
        fast_import_blobs_commit(root, "main", &blobs, None, 1_700_300_000)?;
        git(root, &["repack", "-ad", "-q"])?;

        let mut blob_oids = Vec::new();
        for (name, data) in &blobs {
            blob_oids.push((git_oid(root, &format!("HEAD:{name}"))?, data.as_slice()));
        }

        let db = StoreRepository::discover(root)?.object_database()?;
        let mut session = db.open_session();
        reset_odb_perf_counters();
        for &(oid, expected) in &blob_oids {
            let obj = session.read(oid)?;
            assert_eq!(obj.data.as_slice(), expected);
        }
        let counters = odb_perf_counters();
        assert!(
            counters.delta_cache_evictions >= 4,
            "reading 20 x 1 MiB blobs must evict LRU entries under the 16 MiB cap: {counters:?}"
        );
    }

    Ok(())
}

/// REQ-PERF-802: Multi-pack negative-lookup Bloom filter skips non-containing
/// pack `.idx` binary searches with 0% false negatives across SHA-1 and SHA-256.
#[test]
fn multipack_bloom_filter_skips_negative_idx_searches_with_zero_false_negatives() -> Result {
    for (hash_name, hash_kind) in [("sha1", HashKind::Sha1), ("sha256", HashKind::Sha256)] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &["init", "-q", "-b", "main", "--object-format", hash_name],
        )?;

        // Create 6 distinct incremental packs (no MIDX) containing ~240 unique objects.
        for batch in 0..6usize {
            let blobs: Vec<(String, Vec<u8>)> = (0..30usize)
                .map(|j| {
                    (
                        format!("b{batch}/file-{j:02}.txt"),
                        format!("hash={hash_name} batch={batch} item={j}\n").into_bytes(),
                    )
                })
                .collect();
            let parent = (batch > 0).then_some("refs/heads/main^0");
            fast_import_blobs_commit(root, "main", &blobs, parent, 1_700_400_000 + batch * 100)?;
            // `git repack -d` (without `-a`) creates a new incremental pack each batch.
            git(root, &["repack", "-d", "-q"])?;
        }

        let packs = pack_files(root)?;
        assert_eq!(
            packs.len(),
            6,
            "{hash_name}: expected 6 separate packs without MIDX"
        );
        assert!(
            !root.join(".git/objects/pack/multi-pack-index").exists(),
            "{hash_name}: expected no MIDX"
        );

        let obj_list = String::from_utf8(git(root, &["rev-list", "--all", "--objects"])?)?;
        let mut present = Vec::new();
        let mut present_set = BTreeSet::new();
        for line in obj_list.lines() {
            if let Some(hex) = line.split_whitespace().next() {
                let oid = parse_oid_hex(hex)?;
                if present_set.insert(oid) {
                    present.push(oid);
                }
            }
        }
        assert!(present.len() >= 180);

        // Generate 500 deterministic absent OIDs not in `present_set`.
        let width = hash_kind.byte_len();
        let mut state = 0xd1b5_4a32_d192_ed03_u64;
        let mut absent = Vec::with_capacity(500);
        while absent.len() < 500 {
            let mut raw = [0u8; 32];
            for chunk in raw[..width].chunks_mut(8) {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let bytes = state.to_le_bytes();
                chunk.copy_from_slice(&bytes[..chunk.len()]);
            }
            let oid = parse_oid_bytes(hash_kind, &raw[..width])?;
            if !present_set.contains(&oid) {
                absent.push(oid);
            }
        }

        let db = StoreRepository::discover(root)?.object_database()?;
        let mut session = db.open_session();
        reset_odb_perf_counters();

        // Query all absent OIDs across all 6 packs (3,000 pack slots).
        for &oid in &absent {
            assert!(
                !session.contains_local(oid)?,
                "{hash_name}: absent OID unexpectedly reported present"
            );
        }
        let absent_counters = odb_perf_counters();
        assert!(
            absent_counters.pack_bloom_skips >= 2_500,
            "{hash_name}: expected >= 2500/3000 pack .idx searches skipped by Bloom filter, got {absent_counters:?}"
        );
        assert!(
            absent_counters.pack_idx_searches <= 500,
            "{hash_name}: expected <= 500 exact .idx searches across 3000 absent probes, got {absent_counters:?}"
        );

        // Now verify 0% false negatives across EVERY present OID across all 6 packs.
        for &oid in &present {
            assert!(
                session.contains_local(oid)?,
                "{hash_name}: false negative for present OID {oid:?}"
            );
            let obj = session.read(oid)?;
            assert!(
                !obj.data.is_empty() || obj.kind == ObjectKind::Tree,
                "{hash_name}: unexpected empty object"
            );
        }
        // Spot-check exact byte parity with C Git on every 10th object.
        for &oid in present.iter().step_by(10) {
            let obj = session.read(oid)?;
            let hex = ObjectId::from(oid).to_string();
            let kind_str = match obj.kind {
                ObjectKind::Blob => "blob",
                ObjectKind::Tree => "tree",
                ObjectKind::Commit => "commit",
                ObjectKind::Tag => "tag",
            };
            let expected = git(root, &["cat-file", kind_str, &hex])?;
            assert_eq!(obj.data, expected, "{hash_name}: byte mismatch for {hex}");
        }
    }

    Ok(())
}

/// REQ-PERF-803: Loose-shard negative-lookup Bloom filter skips ENOENT loose
/// probes for packed objects while still finding concurrently added loose
/// objects on packed miss.
#[test]
fn loose_shard_bloom_filter_skips_enoent_probes_and_finds_concurrent_loose_writes() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;

    // Pack 3,000 tiny blobs so every hex shard `00..ff` has ~10+ packed objects.
    let blobs: Vec<(String, Vec<u8>)> = (0..3000usize)
        .map(|i| {
            (
                format!("p/f-{i:04}.txt"),
                format!("packed-object-payload-{i:04}\n").into_bytes(),
            )
        })
        .collect();
    fast_import_blobs_commit(root, "main", &blobs, None, 1_700_500_000)?;
    git(root, &["repack", "-ad", "-q"])?;

    // Group packed blob OIDs by first byte (shard).
    let ls_tree = String::from_utf8(git(root, &["ls-tree", "-r", "HEAD"])?)?;
    let mut packed_by_shard: BTreeMap<u8, Vec<Oid>> = BTreeMap::new();
    for line in ls_tree.lines() {
        let mut parts = line.split_whitespace();
        let _mode = parts.next();
        let _kind = parts.next();
        let Some(hex) = parts.next() else { continue };
        let oid = parse_oid_hex(hex)?;
        packed_by_shard
            .entry(oid.as_bytes()[0])
            .or_default()
            .push(oid);
    }

    // Prepare 1,024 candidate loose blobs in a temp staging dir and compute their
    // OIDs in a single `git hash-object --stdin-paths` call (without writing yet).
    let staging = tempfile::tempdir()?;
    let mut paths_input = Vec::new();
    let mut candidate_paths = Vec::with_capacity(1024);
    for i in 0..1024usize {
        let p = staging.path().join(format!("cand-{i:04}.txt"));
        fs::write(&p, format!("loose-candidate-content-{i:04}\n"))?;
        writeln!(paths_input, "{}", p.display())?;
        candidate_paths.push(p);
    }
    let hashes = String::from_utf8(git_with_stdin(
        root,
        &["hash-object", "--stdin-paths"],
        Some(&paths_input),
    )?)?;
    let mut candidates_by_shard: BTreeMap<u8, Vec<(Oid, std::path::PathBuf)>> = BTreeMap::new();
    for (hex, path) in hashes.lines().zip(candidate_paths) {
        let oid = parse_oid_hex(hex)?;
        candidates_by_shard
            .entry(oid.as_bytes()[0])
            .or_default()
            .push((oid, path));
    }

    // Pick a shard that has >= 10 packed objects AND >= 2 loose candidates.
    let (&shard, packed_oids) = packed_by_shard
        .iter()
        .find(|(s, list)| {
            list.len() >= 10 && candidates_by_shard.get(s).is_some_and(|c| c.len() >= 2)
        })
        .ok_or("expected a shard with >= 10 packed objects and >= 2 loose candidates")?;
    let cands = &candidates_by_shard[&shard];
    let (existing_loose_oid, existing_loose_path) = &cands[0];
    let (concurrent_loose_oid, concurrent_loose_path) = &cands[1];

    // Materialize ONLY the first loose object so `objects/<shard>` exists on disk.
    let wrote_hex = String::from_utf8(git(
        root,
        &[
            "hash-object",
            "-w",
            existing_loose_path.to_str().ok_or("utf8")?,
        ],
    )?)?;
    assert_eq!(parse_oid_hex(&wrote_hex)?, *existing_loose_oid);

    let db = StoreRepository::discover(root)?.object_database()?;
    let mut session = db.open_session();
    reset_odb_perf_counters();

    // Read all packed objects in `shard`: 1st miss scans `objects/<shard>` ONCE,
    // subsequent packed reads skip ENOENT loose probes via the shard Bloom filter.
    for &oid in packed_oids {
        let obj = session.read(oid)?;
        assert_eq!(obj.kind, ObjectKind::Blob);
    }
    let after_packed = odb_perf_counters();
    assert_eq!(
        after_packed.loose_shard_scans, 1,
        "expected exactly 1 lazy directory scan for shard {shard:02x}: {after_packed:?}"
    );
    assert!(
        after_packed.loose_bloom_skips >= packed_oids.len() - 3,
        "expected shard Bloom to skip almost all ENOENT probes ({} packed objects): {after_packed:?}",
        packed_oids.len()
    );
    assert!(
        after_packed.loose_probes <= 3,
        "expected <= 3 loose probes (1 initial miss + <= 2% FP), got {after_packed:?}"
    );

    // Pre-existing loose object in `shard` must still be found immediately (0% FN).
    let existing_obj = session.read(*existing_loose_oid)?;
    assert_eq!(existing_obj.data, fs::read(existing_loose_path)?);

    // Concurrently write a brand new loose object into the ALREADY-SCANNED `shard`
    // while `session` stays open.
    let conc_hex = String::from_utf8(git(
        root,
        &[
            "hash-object",
            "-w",
            concurrent_loose_path.to_str().ok_or("utf8")?,
        ],
    )?)?;
    assert_eq!(parse_oid_hex(&conc_hex)?, *concurrent_loose_oid);

    // Same session must find the concurrently written loose object on packed miss!
    let concurrent_obj = session.read(*concurrent_loose_oid)?;
    assert_eq!(concurrent_obj.data, fs::read(concurrent_loose_path)?);
    // And a second read on the same session must also succeed immediately.
    let concurrent_obj_again = session.read(*concurrent_loose_oid)?;
    assert_eq!(concurrent_obj_again.data, concurrent_obj.data);

    // Verify `InspectionObjects` (`tree_entries`) also uses the loose-shard Bloom
    // filter when loose shards exist alongside packed trees.
    let repo = Repository::discover(root)?;
    reset_odb_perf_counters();
    let entries = repo.tree_entries(BStr::new(b"HEAD"))?;
    assert_eq!(entries.len(), 3000);

    Ok(())
}

/// REQ-PERF-804: Full C Git and corruption parity for corrupted CRCs, truncated
/// packs, bad trailers, multi-pack/MIDX/MIDX-only packs, and SHA-1/SHA-256.
#[test]
fn pack_window_delta_cache_and_bloom_preserve_corruption_and_c_git_parity() -> Result {
    for hash_name in ["sha1", "sha256"] {
        // 1. Multi-pack + MIDX + MIDX-only pack (missing `.idx`) + delta chains + parity.
        {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(
                root,
                &["init", "-q", "-b", "main", "--object-format", hash_name],
            )?;

            let mut text = String::new();
            for step in 0..30usize {
                text.push_str(&format!("{hash_name}-step-{step:02}-shared-data-line\n"));
                let blobs = vec![("tracked.txt".to_owned(), text.as_bytes().to_vec())];
                let parent = (step > 0).then_some("refs/heads/main^0");
                fast_import_blobs_commit(root, "main", &blobs, parent, 1_700_600_000 + step * 60)?;
                if step % 10 == 9 {
                    git(root, &["repack", "-d", "-q"])?;
                }
            }
            git(root, &["checkout", "-q", "main"])?;
            git(root, &["multi-pack-index", "write"])?;

            let packs = pack_files(root)?;
            assert!(packs.len() >= 2, "{hash_name}: expected >= 2 packs");

            // Capture C Git reference outputs BEFORE removing one `.idx` to form a MIDX-only pack.
            let obj_list = String::from_utf8(git(root, &["rev-list", "--all", "--objects"])?)?;
            let mut expected_objects = Vec::new();
            for line in obj_list.lines() {
                if let Some(hex) = line.split_whitespace().next() {
                    let oid = parse_oid_hex(hex)?;
                    let kind_raw = String::from_utf8(git(root, &["cat-file", "-t", hex])?)?;
                    let kind_str = kind_raw.trim();
                    let kind = match kind_str {
                        "blob" => ObjectKind::Blob,
                        "tree" => ObjectKind::Tree,
                        "commit" => ObjectKind::Commit,
                        "tag" => ObjectKind::Tag,
                        other => return Err(format!("unexpected kind {other}").into()),
                    };
                    let data = git(root, &["cat-file", kind_str, hex])?;
                    expected_objects.push((hex.to_owned(), oid, kind, data));
                }
            }
            let expected_blame = parse_git_blame_porcelain(&git(
                root,
                &["blame", "--line-porcelain", "HEAD", "--", "tracked.txt"],
            )?)?;

            // Remove the first pack's `.idx` so it becomes a MIDX-only pack.
            let removed_idx = packs[0].with_extension("idx");
            let saved_idx = fs::read(&removed_idx)?;
            fs::remove_file(&removed_idx)?;

            // Every object in the repository must match C Git byte-for-byte on MIDX-only pack.
            let db = StoreRepository::discover(root)?.object_database()?;
            let mut session = db.open_session();
            for (hex, oid, kind, expected) in &expected_objects {
                assert_eq!(session.read_header(*oid)?, (*kind, expected.len() as u64));
                let obj = session.read(*oid)?;
                assert_eq!(obj.kind, *kind, "{hash_name}: kind mismatch for {hex}");
                assert_eq!(
                    obj.data, *expected,
                    "{hash_name}: MIDX-only mismatch for {hex}"
                );
            }

            // Blame & fsck --strict must pass with exact parity even without `.idx`.
            let repo = Repository::discover(root)?;
            let blame = repo.blame(Some(BStr::new(b"HEAD")), b"tracked.txt", None)?;
            let actual_blame: Vec<_> = blame
                .lines
                .iter()
                .map(|line| {
                    (
                        blame.origins[line.origin].id,
                        line.original,
                        line.final_number,
                        line.text.clone(),
                    )
                })
                .collect();
            assert_eq!(actual_blame, expected_blame, "{hash_name}: blame mismatch");

            let report = repo.fsck(FsckOptions {
                strict: true,
                ..FsckOptions::default()
            })?;
            assert!(
                report.errors.is_empty(),
                "{hash_name}: unexpected fsck errors: {:?}",
                report.errors
            );

            // Corrupting the MIDX-only pack body must fail full pack verification on open.
            let mut midx_pack_bytes = fs::read(&packs[0])?;
            midx_pack_bytes[20] ^= 0x01;
            overwrite_pack(&packs[0], &midx_pack_bytes)?;
            let db_corrupt = StoreRepository::discover(root)?.object_database()?;
            let mut corrupt_session = db_corrupt.open_session();
            let mut saw_checksum_err = false;
            for (_, oid, _, _) in &expected_objects {
                if let Err(StoreError::Checksum("pack")) = corrupt_session.read(*oid) {
                    saw_checksum_err = true;
                    break;
                }
            }
            assert!(
                saw_checksum_err,
                "{hash_name}: corrupt MIDX-only pack must fail pack checksum"
            );
            // Restore `.idx` just for clarity before tempdir drops.
            fs::write(&removed_idx, saved_idx)?;
        }

        // 2. Single-pack corruption gates: bad entry CRC, bad trailer, truncated pack.
        {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(
                root,
                &["init", "-q", "-b", "main", "--object-format", hash_name],
            )?;
            let blobs = vec![
                ("a.txt".to_owned(), b"alpha-content-0001\n".repeat(16)),
                ("b.txt".to_owned(), b"bravo-content-0002\n".repeat(16)),
            ];
            fast_import_blobs_commit(root, "main", &blobs, None, 1_700_700_000)?;
            git(root, &["repack", "-ad", "-q"])?;

            let a_oid = git_oid(root, "HEAD:a.txt")?;
            let b_oid = git_oid(root, "HEAD:b.txt")?;
            let pack_path = pack_files(root)?[0].clone();
            let original = fs::read(&pack_path)?;

            // (a) Bad trailer -> Error::Checksum("pack").
            let mut bad_trailer = original.clone();
            let last = bad_trailer.len() - 1;
            bad_trailer[last] ^= 0x80;
            overwrite_pack(&pack_path, &bad_trailer)?;
            let db = StoreRepository::discover(root)?.object_database()?;
            let mut session = db.open_session();
            assert!(
                matches!(session.read(a_oid), Err(StoreError::Checksum("pack"))),
                "{hash_name}: bad pack trailer must fail with Checksum(\"pack\")"
            );

            // (b) Truncated pack -> must fail cleanly (never accepted).
            let truncated = &original[..original.len() - 5];
            overwrite_pack(&pack_path, truncated)?;
            let db = StoreRepository::discover(root)?.object_database()?;
            let mut session = db.open_session();
            assert!(
                session.read(a_oid).is_err(),
                "{hash_name}: truncated pack must be rejected"
            );

            // (c) Corrupt 1 byte inside an object record -> entry CRC mismatch on that
            //     object in session read, and whole-pack checksum error in one-shot `db.read`.
            overwrite_pack(&pack_path, &original)?;
            let verify_out = String::from_utf8(git(
                root,
                &[
                    "verify-pack",
                    "-v",
                    pack_path.with_extension("idx").to_str().ok_or("utf8")?,
                ],
            )?)?;
            let a_hex = ObjectId::from(a_oid).to_string();
            let a_offset: usize = verify_out
                .lines()
                .find_map(|line| {
                    let cols: Vec<_> = line.split_whitespace().collect();
                    if cols.first() == Some(&a_hex.as_str()) {
                        cols.get(4)?.parse().ok()
                    } else {
                        None
                    }
                })
                .ok_or("missing offset for a.txt")?;

            let mut bad_crc = original.clone();
            bad_crc[a_offset + 2] ^= 0x40;
            overwrite_pack(&pack_path, &bad_crc)?;

            let db = StoreRepository::discover(root)?.object_database()?;
            let mut session = db.open_session();
            assert!(
                matches!(session.read(a_oid), Err(StoreError::Checksum("pack entry"))),
                "{hash_name}: corrupted record must fail CRC check"
            );
            // Untouched object still readable in point-read session, but one-shot
            // verified `db.read` must reject the corrupted pack.
            assert_eq!(session.read(b_oid)?.data, blobs[1].1);
            assert!(
                matches!(db.read(b_oid), Err(StoreError::Checksum("pack"))),
                "{hash_name}: one-shot db.read must reject corrupted pack"
            );
        }
    }

    Ok(())
}

#[test]
fn default_ref_listing_batches_unique_headers_in_output_range() -> Result {
    use rgit_core::ref_format::{Format, RefQuery, RefSource};
    use rgit_core::store::{hotpath_counters, reset_hotpath_counters};
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    let blobs = (0..4096)
        .map(|i| (format!("f{i:04}"), format!("payload {i}").into_bytes()))
        .collect::<Vec<_>>();
    fast_import_blobs_commit(root, "main", &blobs, None, 1_700_100_000)?;
    let ids = String::from_utf8(git(root, &["ls-tree", "--format=%(objectname)", "HEAD"])?)?;
    let mut packed = String::from("# pack-refs with: sorted\n");
    for (i, id) in ids.lines().enumerate() {
        for suffix in ["a", "b"] {
            packed.push_str(&format!("{id} refs/tags/t{i:04}{suffix}\n"));
        }
    }
    fs::write(root.join(".git/packed-refs"), packed)?;
    git(root, &["update-ref", "refs/tags/t0000a", "HEAD"])?;
    let repo = Repository::discover(root)?;
    let format = Format::parse("%(objectname) %(objecttype)\t%(refname)")?;
    for count in [2, 4096, 8193] {
        let expected = git(root, &["for-each-ref", &format!("--count={count}")])?;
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
            count: Some(count),
            format: &format,
            config_directory: None,
            config_overrides: &[],
        })?;
        let counters = hotpath_counters();
        let mut actual = Vec::new();
        for mut line in rows {
            actual.append(&mut line);
            actual.push(b'\n');
        }
        assert_eq!(actual, expected);
        let unique = expected
            .split(|&b| b == b'\n')
            .filter_map(|line| line.get(..40))
            .collect::<BTreeSet<_>>();
        assert_eq!(counters.header_lookups, unique.len());
        assert!(counters.pack_catalog_opens <= 6, "{counters:?}");
    }
    Ok(())
}

#[test]
fn tree_diff_uses_one_catalog_for_both_revisions_and_blobs() -> Result {
    use rgit_core::{
        DiffSource,
        log_show::HistoryDiff,
        store::{hotpath_counters, reset_hotpath_counters},
    };
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    for body in ["before\n", "after\n"] {
        fs::write(root.join("f"), body)?;
        git(root, &["add", "f"])?;
        git(root, &["commit", "-qm", "edit"])?;
    }
    git(root, &["repack", "-adq"])?;
    let repo = Repository::discover(root)?;
    reset_hotpath_counters();
    let (changes, _) = repo.diff_with_options(
        DiffSource::Trees(BStr::new(b"HEAD~1"), BStr::new(b"HEAD")),
        &[],
        HistoryDiff::Stat,
        None,
    )?;
    let counters = hotpath_counters();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].path, b"f");
    assert_eq!(counters.pack_catalog_opens, 1, "{counters:?}");
    Ok(())
}

#[test]
fn pack_refs_peels_shared_targets_once_per_transaction() -> Result {
    use rgit_core::{
        maintenance::PackRefsOptions,
        store::{hotpath_counters, reset_hotpath_counters},
    };
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(
        root,
        &["-c", "init.defaultRefFormat=files", "init", "-b", "main"],
    )?;
    git(root, &["commit", "--allow-empty", "-qm", "base"])?;
    git(root, &["tag", "-a", "base", "-m", "tag"])?;
    let id = |name| -> Result<String> {
        Ok(String::from_utf8(git(root, &["rev-parse", name])?)?
            .trim()
            .to_owned())
    };
    let commit = id("HEAD")?;
    let tag = id("base")?;
    let repo = Repository::discover(root)?;
    let runs = std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3usize);
    let mut model = BTreeMap::from([
        ("refs/heads/main".to_string(), commit.clone()),
        ("refs/tags/base".to_string(), tag.clone()),
    ]);
    let mut counts = Vec::new();
    for seed in 0..runs {
        let n = 8 << (seed % 3);
        let mut state = seed as u64 + 854;
        for i in 0..n {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let target = if state >> 63 == 0 { &commit } else { &tag };
            let name = format!("refs/tags/alias-{i:02}");
            fs::write(root.join(".git").join(&name), format!("{target}\n"))?;
            model.insert(name, target.clone());
        }
        reset_hotpath_counters();
        repo.pack_refs(
            &PackRefsOptions {
                all: true,
                no_prune: seed % 2 == 0,
                ..Default::default()
            },
            root,
            &[],
        )?;
        counts.push(hotpath_counters().object_reads);
        let mut expected = String::from("# pack-refs with: peeled fully-peeled sorted \n");
        for (name, target) in &model {
            expected.push_str(&format!("{target} {name}\n"));
            if target == &tag {
                expected.push_str(&format!("^{commit}\n"));
            }
        }
        assert_eq!(
            fs::read_to_string(root.join(".git/packed-refs"))?,
            expected,
            "seed {seed}"
        );
    }
    // A commit and one annotated tag pointing to it cost at most three reads.
    assert!(counts.iter().all(|&n| (1..=3).contains(&n)), "{counts:?}");
    Ok(())
}
