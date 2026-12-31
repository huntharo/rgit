use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use rgit_core::{
    ObjectId, ObjectKind, Repository,
    plumbing::ObjectReader,
    store::{
        Error as StoreError, HashKind, ObjectKind as StoreObjectKind, Oid,
        Repository as StoreRepository, hotpath_counters,
        odb::{odb_perf_counters, reset_odb_perf_counters},
        reset_hotpath_counters,
    },
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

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
        .env("GIT_AUTHOR_NAME", "W20 Perf Oracle")
        .env("GIT_AUTHOR_EMAIL", "w20@example.invalid")
        .env("GIT_COMMITTER_NAME", "W20 Perf Oracle")
        .env("GIT_COMMITTER_EMAIL", "w20@example.invalid")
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

fn deterministic_incompressible(seed: u64, len: usize) -> Vec<u8> {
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

/// PWR-1241: Medium packs (64 KiB .. 8 MiB, e.g. syn-dag-n8000) must use lazy
/// bounded windows on cold point reads instead of eagerly allocating and reading
/// the entire packfile on open.
#[test]
fn medium_pack_point_read_does_not_eagerly_read_whole_pack() -> Result {
    for hash_name in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &["init", "-q", "-b", "main", "--object-format", hash_name],
        )?;

        // Build a ~2.5 MiB pack (strictly between 64 KiB and 8 MiB) with 120 commits.
        let mut stream = Vec::new();
        for i in 0..120usize {
            let ts = 1_700_000_000 + i * 60;
            let msg = format!("commit {i:03}\n");
            writeln!(stream, "commit refs/heads/main")?;
            writeln!(
                stream,
                "committer W20 Perf <w20@example.invalid> {ts} +0000"
            )?;
            writeln!(stream, "data {}\n{msg}", msg.len())?;
            let blob = deterministic_incompressible(1000 + i as u64, 20 * 1024);
            writeln!(stream, "M 100644 inline assets/blob-{i:03}.bin")?;
            writeln!(stream, "data {}", blob.len())?;
            stream.extend_from_slice(&blob);
            stream.push(b'\n');
        }
        writeln!(stream, "done")?;
        git_with_stdin(root, &["fast-import", "--quiet"], Some(&stream))?;
        git(root, &["repack", "-ad", "-q"])?;

        let packs = pack_files(root)?;
        assert_eq!(packs.len(), 1);
        let pack_len = fs::metadata(&packs[0])?.len();
        assert!(
            pack_len > 2 * 1024 * 1024 && pack_len < 8 * 1024 * 1024,
            "{hash_name}: expected 2..8 MiB pack, got {pack_len} bytes"
        );

        let head_hex = String::from_utf8(git(root, &["rev-parse", "HEAD"])?)?;
        let head_oid = Oid::from_hex(head_hex.trim().as_bytes()).map_err(StoreError::from)?;
        let expected_commit = git(root, &["cat-file", "commit", head_hex.trim()])?;

        let db = StoreRepository::discover(root)?.object_database()?;
        let mut session = db.open_session();
        reset_odb_perf_counters();

        let obj = session.read(head_oid)?;
        let counters = odb_perf_counters();

        assert_eq!(obj.kind, StoreObjectKind::Commit);
        assert_eq!(obj.data, expected_commit);
        assert!(
            (counters.pack_window_bytes as u64) <= 128 * 1024,
            "{hash_name}: single commit read on {pack_len}-byte pack must not eagerly read whole pack: {counters:?}"
        );
        assert!(
            counters.pack_window_fills <= 2,
            "{hash_name}: expected <= 2 lazy window fills for single commit read, got {counters:?}"
        );

        // Sustained long walk across all 120 commits must still reuse windows heavily.
        let rev_list = String::from_utf8(git(root, &["rev-list", "HEAD"])?)?;
        let commits: Vec<Oid> = rev_list
            .lines()
            .map(|h| Oid::from_hex(h.trim().as_bytes()).map_err(StoreError::from))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut walk_session = db.open_session();
        reset_odb_perf_counters();
        for &cid in &commits {
            assert_eq!(walk_session.read(cid)?.kind, StoreObjectKind::Commit);
        }
        let walk_counters = odb_perf_counters();
        assert!(
            walk_counters.pack_window_hits >= 80,
            "{hash_name}: expected strong window reuse across 120 commits: {walk_counters:?}"
        );
    }
    Ok(())
}

/// PWR-1241: Batched header-only lookups (`ObjectReader::batch_info_exact`)
/// must resolve OFS_DELTA chains without payload inflation, without CRC reads,
/// and with bounded pack I/O across both SHA-1 and SHA-256.
#[test]
fn batch_header_lookup_skips_payload_and_crc_reads_with_delta_parity() -> Result {
    for (hash_name, hash_kind) in [("sha1", HashKind::Sha1), ("sha256", HashKind::Sha256)] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &["init", "-q", "-b", "main", "--object-format", hash_name],
        )?;

        let shared: String = (0..200)
            .map(|i| format!("shared-prefix-line-{i:03}-0123456789abcdef\n"))
            .collect();
        let mut stream = Vec::new();
        for c in 0..80usize {
            let ts = 1_700_100_000 + c * 60;
            let msg = format!("rev {c:03}\n");
            writeln!(stream, "commit refs/heads/main")?;
            writeln!(
                stream,
                "committer W20 Perf <w20@example.invalid> {ts} +0000"
            )?;
            writeln!(stream, "data {}\n{msg}", msg.len())?;
            let content = format!("{shared}unique-tail-commit-{c:03}-payload\n");
            writeln!(stream, "M 100644 inline delta.txt")?;
            writeln!(stream, "data {}", content.len())?;
            stream.extend_from_slice(content.as_bytes());
            stream.push(b'\n');
        }
        writeln!(stream, "done")?;
        git_with_stdin(root, &["fast-import", "--quiet"], Some(&stream))?;
        git(root, &["repack", "-adf", "--window=50", "--depth=25", "-q"])?;

        // Add one loose blob so mixed loose + packed precedence is verified too.
        let loose_hex = String::from_utf8(git_with_stdin(
            root,
            &["hash-object", "-w", "--stdin"],
            Some(b"loose-w20-batch-header-object\n"),
        )?)?;
        let loose_id = ObjectId::from_hex(loose_hex.trim().as_bytes())?;

        let raw_list = String::from_utf8(git(
            root,
            &["rev-list", "--all", "--objects", "--no-object-names"],
        )?)?;
        let mut ids: Vec<ObjectId> = raw_list
            .lines()
            .map(|hex| ObjectId::from_hex(hex.trim().as_bytes()))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        ids.push(loose_id);
        let absent_bytes = vec![0xab; hash_kind.byte_len()];
        let absent_id =
            ObjectId::from(Oid::from_bytes(hash_kind, &absent_bytes).map_err(StoreError::from)?);
        ids.push(absent_id);

        // Query C Git as ground truth.
        let mut stdin = Vec::new();
        for id in &ids {
            writeln!(stdin, "{id}")?;
        }
        let git_out = String::from_utf8(git_with_stdin(
            root,
            &["cat-file", "--batch-check"],
            Some(&stdin),
        )?)?;

        let repo = Repository::discover(root)?;
        let mut reader = ObjectReader::new(&repo)?;
        reader.expect_long_walk();
        reset_hotpath_counters();
        reset_odb_perf_counters();

        let infos = reader.batch_info_exact(&ids)?;
        let hot = hotpath_counters();
        let odb = odb_perf_counters();

        let mut actual = String::new();
        for (id, info) in ids.iter().zip(&infos) {
            match info {
                Some(info) => {
                    actual.push_str(&format!("{id} {} {}\n", info.kind.as_str(), info.size));
                }
                None => {
                    actual.push_str(&format!("{id} missing\n"));
                }
            }
        }
        assert_eq!(
            actual, git_out,
            "{hash_name}: batch_info_exact parity mismatch"
        );
        assert_eq!(hot.header_lookups, ids.len(), "{hash_name}: {hot:?}");
        assert!(
            hot.delta_header_bytes > 0,
            "{hash_name}: expected delta headers: {hot:?}"
        );
        assert_eq!(
            hot.pack_record_reads + hot.object_reads + odb.delta_applies,
            0,
            "{hash_name}: header-only batch must never inflate payloads: hot={hot:?} odb={odb:?}"
        );
        assert_eq!(
            odb.point_crc_reads, 0,
            "{hash_name}: header-only batch must never read CRC pages: {odb:?}"
        );

        // Also verify `batch_stream_exact` matches C Git for full contents.
        let sample: Vec<ObjectId> = ids.iter().copied().take(30).collect();
        let mut streamed = Vec::new();
        reader.batch_stream_exact::<Box<dyn std::error::Error>>(&sample, |idx, obj| {
            let obj = obj.ok_or("expected present object")?;
            assert_eq!(obj.id, sample[idx]);
            streamed.push((obj.id, obj.kind, obj.data.len() as u64));
            Ok(())
        })?;
        for ((id, kind, size), info) in streamed.iter().zip(&infos[..30]) {
            let info = info.as_ref().ok_or("missing expected info")?;
            assert_eq!((*kind, *size), (info.kind, info.size), "{hash_name}: {id}");
        }
        assert!(matches!(infos.last(), Some(None)));
        assert_eq!(
            infos[ids.len() - 2].as_ref().map(|i| (i.kind, i.size)),
            Some((ObjectKind::Blob, 30))
        );
    }
    Ok(())
}

/// PWR-1241: `count-objects -v` reads O(1) header bytes per `.idx` when there are
/// no loose objects and uses bounded sorted interpolation / bucket-skipped scans
/// when loose objects exist (never full pack scans or quadratic per-loose reads).
#[test]
fn count_objects_reads_o1_header_when_packed_and_bounds_loose_idx_probes() -> Result {
    for hash_name in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &["init", "-q", "-b", "main", "--object-format", hash_name],
        )?;

        // Create ~2,200 packed objects so `.idx` is > 60 KiB.
        let mut stream = Vec::new();
        writeln!(stream, "commit refs/heads/main")?;
        writeln!(
            stream,
            "committer W20 Perf <w20@example.invalid> 1700200000 +0000"
        )?;
        writeln!(stream, "data 5\ninit\n")?;
        for i in 0..2200usize {
            let body = format!("packed-item-{hash_name}-{i:04}\n");
            writeln!(stream, "M 100644 inline d{}/f{i:04}.txt", i % 16)?;
            writeln!(stream, "data {}", body.len())?;
            stream.extend_from_slice(body.as_bytes());
            stream.push(b'\n');
        }
        writeln!(stream, "done")?;
        git_with_stdin(root, &["fast-import", "--quiet"], Some(&stream))?;
        git(root, &["repack", "-ad", "-q"])?;

        let parse_git_counts = |raw: &[u8]| -> Result<(usize, usize, usize, usize)> {
            let text = std::str::from_utf8(raw)?;
            let mut loose = 0;
            let mut in_pack = 0;
            let mut packs = 0;
            let mut prune = 0;
            for line in text.lines() {
                if let Some(v) = line.strip_prefix("count: ") {
                    loose = v.parse()?;
                } else if let Some(v) = line.strip_prefix("in-pack: ") {
                    in_pack = v.parse()?;
                } else if let Some(v) = line.strip_prefix("packs: ") {
                    packs = v.parse()?;
                } else if let Some(v) = line.strip_prefix("prune-packable: ") {
                    prune = v.parse()?;
                }
            }
            Ok((loose, in_pack, packs, prune))
        };

        // Part A: Zero loose objects -> O(1) 1,032-byte .idx header read only!
        let expected_a = parse_git_counts(&git(root, &["count-objects", "-v"])?)?;
        let repo = Repository::discover(root)?;
        reset_hotpath_counters();
        reset_odb_perf_counters();
        let actual_a = repo.count_objects(true)?;
        let hot_a = hotpath_counters();
        let odb_a = odb_perf_counters();
        assert_eq!(
            (
                actual_a.loose,
                actual_a.packed,
                actual_a.packs,
                actual_a.prune_packable
            ),
            expected_a,
            "{hash_name}: part A parity mismatch"
        );
        assert_eq!(
            odb_a.pack_file_reads + odb_a.pack_window_fills + odb_a.pack_index_rows,
            0,
            "{hash_name}: 0-loose count-objects -v must touch zero OID table pages: {odb_a:?}"
        );
        assert_eq!(
            hot_a.pack_record_reads + hot_a.pack_verifies,
            0,
            "{hash_name}: count-objects -v must never read or verify packs: {hot_a:?}"
        );

        // Part B: Sparse loose objects (5 unique + 3 genuine prune-packable duplicates).
        let mut sparse_dup_list = Vec::new();
        for i in 0..3usize {
            let payload = format!("dup-sparse-loose-{hash_name}-{i}\n");
            let h = git_with_stdin(
                root,
                &["hash-object", "-w", "--stdin"],
                Some(payload.as_bytes()),
            )?;
            sparse_dup_list.extend_from_slice(&h);
        }
        let pack_base = root.join(".git/objects/pack/pack-dup-b");
        git_with_stdin(
            root,
            &["pack-objects", "-q", pack_base.to_str().ok_or("utf8")?],
            Some(&sparse_dup_list),
        )?;
        for i in 0..5usize {
            let payload = format!("unique-sparse-loose-{hash_name}-{i}\n");
            git_with_stdin(
                root,
                &["hash-object", "-w", "--stdin"],
                Some(payload.as_bytes()),
            )?;
        }
        let expected_b = parse_git_counts(&git(root, &["count-objects", "-v"])?)?;
        assert_eq!(expected_b.0, 8);
        assert_eq!(expected_b.3, 3);
        reset_odb_perf_counters();
        let actual_b = repo.count_objects(true)?;
        let odb_b = odb_perf_counters();
        assert_eq!(
            (
                actual_b.loose,
                actual_b.packed,
                actual_b.packs,
                actual_b.prune_packable
            ),
            expected_b,
            "{hash_name}: part B sparse loose parity mismatch"
        );
        // Sorted 8 KiB interpolation-windowed probes read at most ~2 pages per loose object
        // across both packs (far below old unbuffered binary search or full-.idx scan!).
        assert!(
            odb_b.pack_file_reads <= 24,
            "{hash_name}: expected <= 24 pread64s for 8 sparse loose objects across 2 packs, got {odb_b:?}"
        );

        // Part C: Dense loose objects (30 unique + 10 more duplicates -> bucket-skipped chunk merge).
        let mut dense_dup_list = Vec::new();
        for i in 3..13usize {
            let payload = format!("dup-dense-loose-{hash_name}-{i}\n");
            let h = git_with_stdin(
                root,
                &["hash-object", "-w", "--stdin"],
                Some(payload.as_bytes()),
            )?;
            dense_dup_list.extend_from_slice(&h);
        }
        let pack_base_c = root.join(".git/objects/pack/pack-dup-c");
        git_with_stdin(
            root,
            &["pack-objects", "-q", pack_base_c.to_str().ok_or("utf8")?],
            Some(&dense_dup_list),
        )?;
        for i in 5..35usize {
            let payload = format!("unique-dense-loose-{hash_name}-{i}\n");
            git_with_stdin(
                root,
                &["hash-object", "-w", "--stdin"],
                Some(payload.as_bytes()),
            )?;
        }
        let expected_c = parse_git_counts(&git(root, &["count-objects", "-v"])?)?;
        assert_eq!(expected_c.3, 13);
        let actual_c = repo.count_objects(true)?;
        assert_eq!(
            (
                actual_c.loose,
                actual_c.packed,
                actual_c.packs,
                actual_c.prune_packable
            ),
            expected_c,
            "{hash_name}: part C dense loose parity mismatch"
        );
    }
    Ok(())
}
