//! Layer 3 integration tests for default-on auto-bloat detection, promotion,
//! `rgit.repackPlanner = auto | hierarchical | legacy`, strict Run #2 idempotency,
//! incompressible media non-promotion, unique single-version large text anti-thrashing,
//! multi-ref non-HEAD bloat, `.keep` / `--keep-pack` / `--keep-largest-pack` / `.mtimes`
//! exclusions, `--cruft` + bitmaps/MIDX, SHA-1 & SHA-256, and thread-count determinism.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
};

use rgit_core::{
    Repository,
    maintenance::{
        GcOptions, Prune, RepackOptions, last_repack_bloat_telemetry, reset_repack_bloat_telemetry,
    },
    store::{hotpath_counters, reset_hotpath_counters},
};

use crate::common::{Result, fsck, git, git_command};

const HASHES: [&str; 2] = ["sha1", "sha256"];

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

fn total_pack_bytes(root: &Path) -> Result<u64> {
    let mut sum = 0u64;
    for p in pack_files_with_ext(root, "pack")? {
        sum += fs::metadata(p)?.len();
    }
    Ok(sum)
}

fn pack_dir_snapshot(root: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let mut entries = Vec::new();
    let dir = root.join(".git/objects/pack");
    if dir.exists() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(!name.starts_with(".rgit-"), "leaked temp entry {name}");
            entries.push((name, fs::read(entry.path())?));
        }
    }
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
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

/// Generate a compressible JSON payload of ~220 KiB raw (~70 KiB compressed) with
/// deterministic per-revision edits so consecutive versions share >99% of bytes.
fn build_compressible_json_base(seed: u64, records: usize) -> String {
    let mut state = seed;
    let mut next = || -> u64 {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    let mut s = String::with_capacity(records * 96);
    for i in 0..records {
        let v = next();
        s.push_str(&format!(
            "{{\"id\":{i:05},\"tag\":\"session_event_{}\",\"hash\":\"{:016x}\",\"status\":\"ok\"}}\n",
            i % 64,
            v
        ));
    }
    s
}

/// Build a single bloated pack with un-deltified multi-version compressible JSON blobs
/// (via `git repack -a -d --window=0`) so it exercises the single-pack `retained = Some(...)`
/// bypass under `rgit.repackPlanner=auto`.
fn build_bloated_undeltified_repo(root: &Path, hash: &str, branch: &str, revs: usize) -> Result {
    let base = build_compressible_json_base(0x1234_5678, 4000);
    let mut stream = String::new();
    stream.push_str(
        "commit refs/heads/main\nmark :1\ncommitter Dev <d@example.org> 1700000000 +0000\ndata 4\ninit\nM 100644 inline README.md\ndata 6\nhello\n",
    );
    for r in 0..revs {
        stream.push_str(&format!(
            "commit {branch}\ncommitter Dev <d@example.org> {} +0000\ndata 6\nr{r:04}\n{}",
            1_700_000_100 + r * 30,
            if r == 0 && branch != "refs/heads/main" {
                "from :1\n"
            } else {
                ""
            },
        ));
        let body = format!("{base}{{\"revision\":{r:05},\"delta\":\"tail\"}}\n");
        stream.push_str(&format!(
            "M 100644 inline traces/agent.tm.jsonl\ndata {}\n{body}\n",
            body.len()
        ));
    }
    run_fast_import(root, hash, &stream)?;
    git(root, &["repack", "-a", "-d", "-q", "--window=0"])?;
    assert_eq!(pack_files_with_ext(root, "pack")?.len(), 1);
    Ok(())
}

/// Build a single pack containing genuinely bloated `OBJ_OFS_DELTA` records (`>= 32 KiB`
/// compressed, `>= 128 KiB` raw) by crafting two large unrelated-tail files and forcing
/// cross-blob delta encoding via `--window=10 --depth=10` on interleaved large pseudo-JSONs
/// whose edits insert ~140 KiB of moderately compressible lines into a 400 KiB file!
/// Wait: we also construct a real Git packfile directly with an oversized `OBJ_OFS_DELTA`
/// (`raw >= 140 KiB`, `comp >= 48 KiB`) and index it with `git index-pack --strict` so
/// `git fsck --strict` and `git verify-pack -v` both accept it AND our bloated-delta
/// detector (`bloated_delta_bytes`) triggers directly!
fn build_bloated_delta_pack_repo(root: &Path, hash: &str) -> Result {
    // 1. Create a real repo with 10 revisions of `logs/stream.tm.jsonl` (each ~200 KiB raw,
    //    ~75 KiB compressed, differing by 1 line -> should shrink to ~80 KiB total after
    //    hierarchical repack!) PLUS 1 unrelated decoy base blob of ~200 KiB.
    let base_a = build_compressible_json_base(0xaaaa_1111, 3200);
    let base_b = build_compressible_json_base(0xbbbb_2222, 3200);
    let mut stream = String::new();
    stream.push_str(&format!(
        "commit refs/heads/main\ncommitter Dev <d@example.org> 1700000000 +0000\ndata 4\ninit\nM 100644 inline decoy.json\ndata {}\n{base_b}\n",
        base_b.len()
    ));
    for r in 0..10usize {
        let body = format!("{base_a}{{\"seq\":{r}}}\n");
        stream.push_str(&format!(
            "commit refs/heads/main\ncommitter Dev <d@example.org> {} +0000\ndata 5\nr{r:04}\nM 100644 inline logs/stream.tm.jsonl\ndata {}\n{body}\n",
            1_700_000_100 + r * 30,
            body.len()
        ));
    }
    run_fast_import(root, hash, &stream)?;
    git(root, &["repack", "-a", "-d", "-q"])?;

    // Collect every object in the repo and rewrite a valid Git packfile where all 10
    // revisions of `logs/stream.tm.jsonl` are stored as poor cross-path `OBJ_OFS_DELTA`s
    // against `decoy.json` (literal insert delta of ~200 KiB raw / ~75 KiB compressed!).
    let decoy_oid = String::from_utf8(git(root, &["rev-parse", "HEAD:decoy.json"])?.stdout)?
        .trim()
        .to_owned();
    let mut stream_oids = BTreeSet::new();
    let rev_list = String::from_utf8(git(root, &["rev-list", "HEAD"])?.stdout)?;
    for c in rev_list.lines() {
        let out = git_command(root)
            .args(["rev-parse", &format!("{c}:logs/stream.tm.jsonl")])
            .output()?;
        if out.status.success() {
            stream_oids.insert(String::from_utf8(out.stdout)?.trim().to_owned());
        }
    }
    assert_eq!(stream_oids.len(), 10);

    let all_list = String::from_utf8(
        git(
            root,
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objectname) %(objecttype)",
            ],
        )?
        .stdout,
    )?;
    let mut other_oids: Vec<(String, String)> = Vec::new();
    for line in all_list.lines() {
        if let Some((oid, kind)) = line.split_once(' ')
            && oid != decoy_oid
            && !stream_oids.contains(oid)
        {
            other_oids.push((oid.to_owned(), kind.to_owned()));
        }
    }

    let read_obj = |oid: &str, kind: &str| -> Result<Vec<u8>> {
        Ok(git(root, &["cat-file", kind, oid])?.stdout)
    };

    let encode_pack_hdr = |out: &mut Vec<u8>, ty: u8, mut size: usize| {
        let mut byte = (ty << 4) | ((size & 0x0f) as u8);
        size >>= 4;
        while size > 0 {
            out.push(byte | 0x80);
            byte = (size & 0x7f) as u8;
            size >>= 7;
        }
        out.push(byte);
    };
    let encode_ofs = |out: &mut Vec<u8>, mut dist: u64| {
        let mut buf = [0u8; 10];
        let mut idx = buf.len() - 1;
        buf[idx] = (dist & 0x7f) as u8;
        while dist > 127 {
            dist = (dist >> 7) - 1;
            idx -= 1;
            buf[idx] = 0x80 | ((dist & 0x7f) as u8);
        }
        out.extend_from_slice(&buf[idx..]);
    };
    let encode_varint = |out: &mut Vec<u8>, mut v: usize| loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v > 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    };
    let zlib_compress = |data: &[u8]| -> Vec<u8> {
        let mut d = zlib_rs::Deflate::new(6, true, 15);
        let mut out = Vec::new();
        let mut scratch = vec![0u8; 64 * 1024];
        let mut input = data;
        loop {
            let bi = d.total_in();
            let bo = d.total_out();
            let flush = if input.is_empty() {
                zlib_rs::DeflateFlush::Finish
            } else {
                zlib_rs::DeflateFlush::NoFlush
            };
            let st = d.compress(input, &mut scratch, flush);
            input = &input[(d.total_in() - bi) as usize..];
            out.extend_from_slice(&scratch[..(d.total_out() - bo) as usize]);
            if matches!(st, Ok(zlib_rs::Status::StreamEnd)) {
                break;
            }
        }
        out
    };

    let total_count = 1 + other_oids.len() + stream_oids.len();
    let mut pack = Vec::new();
    pack.extend_from_slice(b"PACK\0\0\0\x02");
    pack.extend_from_slice(&(total_count as u32).to_be_bytes());

    // Emit decoy base blob first.
    let decoy_offset = pack.len() as u64;
    let decoy_data = read_obj(&decoy_oid, "blob")?;
    encode_pack_hdr(&mut pack, 3, decoy_data.len());
    pack.extend_from_slice(&zlib_compress(&decoy_data));

    // Emit all other objects (commits/trees/README).
    for (oid, kind) in &other_oids {
        let data = read_obj(oid, kind)?;
        let ty = match kind.as_str() {
            "commit" => 1,
            "tree" => 2,
            "blob" => 3,
            "tag" => 4,
            _ => unreachable!(),
        };
        encode_pack_hdr(&mut pack, ty, data.len());
        pack.extend_from_slice(&zlib_compress(&data));
    }

    // Emit each of the 10 `stream.tm.jsonl` blobs as a bloated cross-path `OBJ_OFS_DELTA`
    // against `decoy.json` (literal insert delta: raw ~200 KiB >= 128 KiB, comp ~75 KiB >= 32 KiB).
    for oid in &stream_oids {
        let target = read_obj(oid, "blob")?;
        let mut delta = Vec::with_capacity(target.len() + 2048);
        encode_varint(&mut delta, decoy_data.len());
        encode_varint(&mut delta, target.len());
        for chunk in target.chunks(127) {
            delta.push(chunk.len() as u8);
            delta.extend_from_slice(chunk);
        }
        let rec_off = pack.len() as u64;
        encode_pack_hdr(&mut pack, 6, delta.len());
        encode_ofs(&mut pack, rec_off - decoy_offset);
        pack.extend_from_slice(&zlib_compress(&delta));
    }

    // Append cryptographic pack trailer.
    let trailer = if hash == "sha1" {
        let mut h = sha1dc::Hasher::new();
        h.update(&pack);
        h.finalize().map_err(|_| "sha1dc")?.as_bytes().to_vec()
    } else {
        use sha2::Digest as _;
        let mut h = sha2::Sha256::new();
        h.update(&pack);
        h.finalize().to_vec()
    };
    pack.extend_from_slice(&trailer);

    // Replace the pack directory with our valid bloated-delta pack indexed by stock C Git.
    let pack_dir = root.join(".git/objects/pack");
    for entry in fs::read_dir(&pack_dir)? {
        fs::remove_file(entry?.path())?;
    }
    let hex: String = trailer.iter().map(|b| format!("{b:02x}")).collect();
    let new_pack = pack_dir.join(format!("pack-{hex}.pack"));
    fs::write(&new_pack, &pack)?;
    git(
        root,
        &["index-pack", "--strict", new_pack.to_str().ok_or("pack")?],
    )?;
    fsck(root)?;
    assert_eq!(pack_files_with_ext(root, "pack")?.len(), 1);
    Ok(())
}

#[test]
fn auto_bloat_promotes_bloated_deltas_and_is_strictly_idempotent_sha1_and_sha256() -> Result {
    for hash in HASHES {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        build_bloated_delta_pack_repo(root, hash)?;
        git(root, &["config", "rgit.repackAutoBloatMinBytes", "64k"])?;

        let before_bytes = total_pack_bytes(root)?;
        let before_objs = all_object_sizes(root)?;
        assert!(
            before_bytes > 500 * 1024,
            "{hash}: expected bloated delta pack >500 KiB, got {before_bytes}"
        );

        // Run #1: exact default `gc --no-detach` (NO -f, NO --aggressive!) auto-promotes!
        reset_repack_bloat_telemetry();
        Repository::discover(root)?.gc_with_options(GcOptions {
            prune: Prune::No,
            ..Default::default()
        })?;
        let t1 = last_repack_bloat_telemetry();
        assert!(
            t1.promoted,
            "{hash}: expected Run #1 auto-promotion ({t1:?})"
        );
        assert!(
            t1.bloated_delta_bytes > 400 * 1024,
            "{hash}: expected bloated_delta_bytes detection ({t1:?})"
        );
        let after1_bytes = total_pack_bytes(root)?;
        assert!(
            after1_bytes * 2 < before_bytes,
            "{hash}: expected >50% shrink from bloated deltas ({before_bytes} -> {after1_bytes})"
        );
        fsck(root)?;
        assert_eq!(all_object_sizes(root)?, before_objs);

        // Run #2: immediate 2nd `gc --no-detach` MUST NOT re-promote (fast retained path!).
        let snap_after_run1 = pack_dir_snapshot(root)?;
        reset_repack_bloat_telemetry();
        reset_hotpath_counters();
        Repository::discover(root)?.gc_with_options(GcOptions {
            prune: Prune::No,
            ..Default::default()
        })?;
        let t2 = last_repack_bloat_telemetry();
        let w2 = hotpath_counters();
        assert!(!t2.promoted, "{hash}: Run #2 must NOT re-promote ({t2:?})");
        assert_eq!(
            t2.skipped_planned_packs, 1,
            "{hash}: expected planned pack skip"
        );
        assert_eq!(
            t2.scanned_objects, 0,
            "{hash}: Run #2 must scan 0 headers on planned pack"
        );
        assert_eq!(
            w2.packed_objects, 0,
            "{hash}: Run #2 must retain pack without re-encoding"
        );
        assert_eq!(pack_dir_snapshot(root)?, snap_after_run1);

        // Run #3: EVEN if `objects/info/rgit-repack-planned` is deleted, stateless header
        // inspection STILL sees zero bloated deltas and does NOT re-promote!
        let stamp = root.join(".git/objects/info/rgit-repack-planned");
        assert!(stamp.exists(), "{hash}: expected planned-packs stamp");
        fs::remove_file(&stamp)?;
        reset_repack_bloat_telemetry();
        reset_hotpath_counters();
        Repository::discover(root)?.gc_with_options(GcOptions {
            prune: Prune::No,
            ..Default::default()
        })?;
        let t3 = last_repack_bloat_telemetry();
        assert!(
            !t3.promoted,
            "{hash}: stateless Run #3 after deleting stamp must NOT re-promote ({t3:?})"
        );
        assert_eq!(t3.bloated_delta_bytes, 0);
        assert_eq!(hotpath_counters().packed_objects, 0);
        fsck(root)?;
    }
    Ok(())
}

#[test]
fn auto_bloat_promotes_undeltified_full_blobs_and_non_head_upstream_branch() -> Result {
    for hash in HASHES {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        // Bloat lives exclusively on `refs/remotes/upstream/main`, NOT `HEAD` (`refs/heads/main`).
        build_bloated_undeltified_repo(root, hash, "refs/remotes/upstream/main", 16)?;
        git(root, &["config", "rgit.repackAutoBloatMinBytes", "64k"])?;

        let before_bytes = total_pack_bytes(root)?;
        let before_objs = all_object_sizes(root)?;
        assert!(
            before_bytes > 800 * 1024,
            "{hash}: expected >800 KiB bloated pack"
        );

        // Run #1: ordinary `repack -a -d` bypasses `retained = Some(...)` and shrinks bloat!
        reset_repack_bloat_telemetry();
        Repository::discover(root)?.repack(RepackOptions {
            all: true,
            delete: true,
            ..Default::default()
        })?;
        let t1 = last_repack_bloat_telemetry();
        assert!(t1.promoted, "{hash}: expected Run #1 promotion ({t1:?})");
        assert!(
            t1.bloated_full_blob_bytes > 600 * 1024,
            "{hash}: expected bloated_full_blob_bytes ({t1:?})"
        );
        let after1_bytes = total_pack_bytes(root)?;
        assert!(
            after1_bytes * 5 < before_bytes,
            "{hash}: expected >80% shrink on non-HEAD branch bloat ({before_bytes} -> {after1_bytes})"
        );
        fsck(root)?;
        assert_eq!(all_object_sizes(root)?, before_objs);

        // Run #2: strictly idempotent (both with and without planned stamp!).
        reset_repack_bloat_telemetry();
        reset_hotpath_counters();
        Repository::discover(root)?.repack(RepackOptions {
            all: true,
            delete: true,
            ..Default::default()
        })?;
        let t2 = last_repack_bloat_telemetry();
        assert!(!t2.promoted, "{hash}: Run #2 must not re-promote ({t2:?})");
        assert_eq!(hotpath_counters().packed_objects, 0);

        // Remove stamp and verify statelessly clean too.
        let _ = fs::remove_file(root.join(".git/objects/info/rgit-repack-planned"));
        reset_repack_bloat_telemetry();
        reset_hotpath_counters();
        Repository::discover(root)?.repack(RepackOptions {
            all: true,
            delete: true,
            ..Default::default()
        })?;
        assert!(!last_repack_bloat_telemetry().promoted);
        assert_eq!(hotpath_counters().packed_objects, 0);
    }
    Ok(())
}

#[test]
fn planner_modes_auto_hierarchical_legacy_and_fail_closed_invalid_config() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    build_bloated_undeltified_repo(root, "sha1", "refs/heads/main", 12)?;
    git(root, &["config", "rgit.repackAutoBloatMinBytes", "64k"])?;

    let before_bytes = total_pack_bytes(root)?;
    let before_snap = pack_dir_snapshot(root)?;

    // 1. Invalid `rgit.repackPlanner` and `rgit.repackAutoBloatMinBytes` fail closed before writes.
    for (key, bad) in [
        ("rgit.repackPlanner", "invalid-mode"),
        ("rgit.repackPlanner", ""),
        ("rgit.repackAutoBloatMinBytes", "not-a-size"),
    ] {
        git(root, &["config", key, bad])?;
        assert!(
            Repository::discover(root)?
                .repack(RepackOptions {
                    all: true,
                    delete: true,
                    ..Default::default()
                })
                .is_err(),
            "repack must fail closed on {key}={bad}"
        );
        assert!(
            Repository::discover(root)?
                .gc_with_options(GcOptions {
                    prune: Prune::No,
                    ..Default::default()
                })
                .is_err(),
            "gc must fail closed on {key}={bad}"
        );
        assert_eq!(pack_dir_snapshot(root)?, before_snap);
        git(root, &["config", "--unset", key])?;
    }
    // Restore threshold for subsequent assertions.
    git(root, &["config", "rgit.repackAutoBloatMinBytes", "64k"])?;

    // 2. `legacy` (case-insensitive) NEVER auto-promotes on ordinary `repack -a -d` or `gc`.
    git(root, &["config", "rgit.repackPlanner", "LeGaCy"])?;
    reset_repack_bloat_telemetry();
    reset_hotpath_counters();
    Repository::discover(root)?.repack(RepackOptions {
        all: true,
        delete: true,
        ..Default::default()
    })?;
    assert!(!last_repack_bloat_telemetry().promoted);
    assert_eq!(hotpath_counters().packed_objects, 0);
    assert_eq!(total_pack_bytes(root)?, before_bytes);

    // 3. Under `legacy`, explicit `-f` (`no_reuse_delta=true`) STILL uses hierarchical planner!
    let legacy_f = tempfile::tempdir()?;
    copy_dir_recursive(root, legacy_f.path())?;
    Repository::discover(legacy_f.path())?.repack(RepackOptions {
        all: true,
        delete: true,
        no_reuse_delta: true,
        ..Default::default()
    })?;
    assert!(
        total_pack_bytes(legacy_f.path())? * 4 < before_bytes,
        "legacy + -f must still run hierarchical planner"
    );
    fsck(legacy_f.path())?;

    // 4. `hierarchical` (case-insensitive) ALWAYS runs hierarchical planner on full repacks
    //    even on a tiny healthy repo well below `rgit.repackAutoBloatMinBytes`!
    let healthy = tempfile::tempdir()?;
    let hroot = healthy.path();
    git(hroot, &["init", "-q", "-b", "main"])?;
    git(hroot, &["config", "gc.auto", "0"])?;
    git(hroot, &["config", "maintenance.auto", "false"])?;
    for i in 0..6usize {
        fs::write(
            hroot.join("note.txt"),
            format!("{}rev={i}\n", "small healthy file\n".repeat(40)),
        )?;
        git(hroot, &["add", "note.txt"])?;
        git(hroot, &["commit", "-qm", &format!("c{i}")])?;
    }
    git(hroot, &["repack", "-a", "-d", "-q"])?;
    git(hroot, &["config", "rgit.repackPlanner", "HIERARCHICAL"])?;
    reset_repack_bloat_telemetry();
    reset_hotpath_counters();
    Repository::discover(hroot)?.repack(RepackOptions {
        all: true,
        delete: true,
        ..Default::default()
    })?;
    assert!(last_repack_bloat_telemetry().promoted);
    assert!(hotpath_counters().packed_objects > 0);
    fsck(hroot)?;
    Ok(())
}

#[test]
fn incompressible_media_repo_never_triggers_auto_promotion() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "maintenance.auto", "false"])?;
    // Even with the lowest threshold (0 = ratio-only), incompressible media MUST NOT trigger!
    git(root, &["config", "rgit.repackAutoBloatMinBytes", "0"])?;

    let mut rng = 0xdead_beef_cafe_babeu64;
    let mut next_byte = || -> u8 {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng & 0xff) as u8
    };
    for (idx, ext) in ["png", "mp4", "zip", "jpg", "png", "mp4", "zip", "jpg"]
        .iter()
        .enumerate()
    {
        let mut data = vec![0u8; 160 * 1024];
        for b in &mut data {
            *b = next_byte();
        }
        fs::write(root.join(format!("asset_{idx:02}.{ext}")), &data)?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", &format!("media {idx}")])?;
    }
    git(root, &["repack", "-a", "-d", "-q", "--window=0"])?;
    assert!(total_pack_bytes(root)? > 1024 * 1024);

    let before_snap = pack_dir_snapshot(root)?;
    reset_repack_bloat_telemetry();
    reset_hotpath_counters();
    Repository::discover(root)?.gc_with_options(GcOptions {
        prune: Prune::No,
        ..Default::default()
    })?;
    let t = last_repack_bloat_telemetry();
    assert!(
        !t.promoted,
        "incompressible media repo must NEVER promote ({t:?})"
    );
    assert_eq!(t.bloated_delta_bytes, 0);
    assert_eq!(t.bloated_full_blob_bytes, 0);
    assert_eq!(t.compressible_full_blob_bytes, 0);
    assert_eq!(hotpath_counters().packed_objects, 0);
    // Verify original pack stayed retained.
    assert!(
        before_snap
            .iter()
            .filter(|(n, _)| n.ends_with(".pack"))
            .all(|(n, _)| root.join(".git/objects/pack").join(n).exists())
    );
    fsck(root)?;
    Ok(())
}

/// Generate a compressible text file whose vocabulary and delimiters are unique to
/// `file_id`, so unrelated files share no long substrings and C Git stores each as a
/// full blob rather than a bloated cross-file delta.
fn build_distinct_unique_text(file_id: usize, records: usize) -> String {
    let mut state = 0x51a7_0000_0000_0001u64 ^ ((file_id as u64 + 1).wrapping_mul(0x9e37_79b9));
    let mut next = || -> u64 {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    let mut s = String::with_capacity(records * 96);
    let prefix = format!("F{file_id:02}_DOC_REC");
    let suffix = format!("END_UNIT_{file_id:02}");
    for i in 0..records {
        let v = next();
        s.push_str(&format!(
            "{prefix}[{i:05}]::k{file_id:02}_{:02}={v:016x}::{suffix}\n",
            i % 32
        ));
    }
    s
}

#[test]
fn unique_single_version_large_text_files_never_thrash_on_repeat_gc() -> Result {
    // Case A: 1 commit with 12 genuinely unique compressible ~180 KiB text files ->
    // Run #1 AND Run #2 both skip promotion immediately (`commit_count < 2`, 0 bloated deltas).
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;
        git(root, &["config", "gc.auto", "0"])?;
        git(root, &["config", "maintenance.auto", "false"])?;
        git(root, &["config", "rgit.repackAutoBloatMinBytes", "64k"])?;
        for i in 0..12usize {
            let body = build_distinct_unique_text(i, 3600);
            fs::write(root.join(format!("uniq_{i:02}.txt")), body)?;
        }
        git(root, &["add", "."])?;
        git(
            root,
            &["commit", "-qm", "single commit with unique big files"],
        )?;
        git(root, &["repack", "-a", "-d", "-q"])?;

        for run in 1..=2 {
            reset_repack_bloat_telemetry();
            reset_hotpath_counters();
            Repository::discover(root)?.gc_with_options(GcOptions {
                prune: Prune::No,
                ..Default::default()
            })?;
            let t = last_repack_bloat_telemetry();
            assert!(
                !t.promoted,
                "single-commit Run #{run} must not promote ({t:?})"
            );
            assert_eq!(t.bloated_delta_bytes, 0);
            assert_eq!(hotpath_counters().packed_objects, 0);
        }
    }

    // Case B: 12 commits each adding ONE unique ~200 KiB text file of the EXACT SAME size
    // (0 shared content!). Even if Run #1 promotes once, Run #2 MUST NOT re-promote, AND
    // after adding a tiny new commit (Run #3 fast reuse), Run #4 MUST STILL NOT re-promote!
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;
        git(root, &["config", "gc.auto", "0"])?;
        git(root, &["config", "maintenance.auto", "false"])?;
        git(root, &["config", "rgit.repackAutoBloatMinBytes", "64k"])?;
        for i in 0..12usize {
            let body = build_distinct_unique_text(i + 100, 3600);
            fs::write(root.join(format!("dataset_{i:02}.txt")), body)?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", &format!("add dataset {i}")])?;
        }
        git(root, &["repack", "-a", "-d", "-q"])?;

        // Run #1: may promote once and stamp the resulting pack as hierarchically planned.
        Repository::discover(root)?.gc_with_options(GcOptions {
            prune: Prune::No,
            ..Default::default()
        })?;
        fsck(root)?;

        // Run #2: MUST NOT re-promote!
        reset_repack_bloat_telemetry();
        reset_hotpath_counters();
        Repository::discover(root)?.gc_with_options(GcOptions {
            prune: Prune::No,
            ..Default::default()
        })?;
        let t2 = last_repack_bloat_telemetry();
        assert!(
            !t2.promoted,
            "multi-commit unique-text Run #2 thrashed! ({t2:?})"
        );
        assert_eq!(hotpath_counters().packed_objects, 0);

        // Add 1 tiny commit, run #3 (fast reuse inherits planned status), then run #4 MUST NOT thrash!
        fs::write(root.join("tiny.txt"), b"tiny update\n")?;
        git(root, &["add", "tiny.txt"])?;
        git(root, &["commit", "-qm", "tiny"])?;

        reset_repack_bloat_telemetry();
        Repository::discover(root)?.gc_with_options(GcOptions {
            prune: Prune::No,
            ..Default::default()
        })?;
        assert!(
            !last_repack_bloat_telemetry().promoted,
            "Run #3 after tiny commit must take fast reuse without re-planning"
        );

        reset_repack_bloat_telemetry();
        reset_hotpath_counters();
        Repository::discover(root)?.gc_with_options(GcOptions {
            prune: Prune::No,
            ..Default::default()
        })?;
        let t4 = last_repack_bloat_telemetry();
        assert!(
            !t4.promoted,
            "Run #4 after tiny-commit reuse thrashed! ({t4:?})"
        );
        assert_eq!(hotpath_counters().packed_objects, 0);
        fsck(root)?;
    }

    // Case C: 12 unique JSON files sharing boilerplate keys that C Git cross-deltified into
    // bloated deltas in a single commit -> Run #1 may promote once, Run #2 MUST NOT thrash!
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;
        git(root, &["config", "gc.auto", "0"])?;
        git(root, &["config", "maintenance.auto", "false"])?;
        git(root, &["config", "rgit.repackAutoBloatMinBytes", "64k"])?;
        for i in 0..12u64 {
            let body = build_compressible_json_base(0x1000 + i * 7919, 2400);
            fs::write(root.join(format!("shared_schema_{i:02}.json")), body)?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "shared-schema unique jsons"])?;
        git(root, &["repack", "-a", "-d", "-q"])?;

        Repository::discover(root)?.gc_with_options(GcOptions {
            prune: Prune::No,
            ..Default::default()
        })?;
        fsck(root)?;

        reset_repack_bloat_telemetry();
        reset_hotpath_counters();
        Repository::discover(root)?.gc_with_options(GcOptions {
            prune: Prune::No,
            ..Default::default()
        })?;
        let t2 = last_repack_bloat_telemetry();
        assert!(
            !t2.promoted,
            "shared-schema unique-JSON Run #2 thrashed! ({t2:?})"
        );
        assert_eq!(hotpath_counters().packed_objects, 0);
        fsck(root)?;
    }
    Ok(())
}

#[test]
fn excluded_keep_largest_keep_pack_dot_keep_and_cruft_mtimes_are_never_inspected() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    build_bloated_undeltified_repo(root, "sha1", "refs/heads/main", 14)?;
    git(root, &["config", "rgit.repackAutoBloatMinBytes", "64k"])?;

    let bloated_pack = pack_files_with_ext(root, "pack")?
        .into_iter()
        .next()
        .ok_or("missing bloated pack")?;
    let bloated_name = bloated_pack
        .file_name()
        .ok_or("pack name")?
        .as_encoded_bytes()
        .to_vec();
    let bloated_len = fs::metadata(&bloated_pack)?.len();

    // Add a second small healthy pack.
    fs::write(root.join("small.txt"), b"small healthy file\n")?;
    git(root, &["add", "small.txt"])?;
    git(root, &["commit", "-qm", "small"])?;
    git(root, &["repack", "-d", "-q"])?;
    assert_eq!(pack_files_with_ext(root, "pack")?.len(), 2);

    // 1. `--keep-largest-pack`: excludes the bloated largest pack -> NEVER inspected, NO promotion!
    {
        let c = tempfile::tempdir()?;
        copy_dir_recursive(root, c.path())?;
        reset_repack_bloat_telemetry();
        Repository::discover(c.path())?.gc_with_options(GcOptions {
            prune: Prune::No,
            keep_largest_pack: true,
            ..Default::default()
        })?;
        let t = last_repack_bloat_telemetry();
        assert!(!t.promoted, "--keep-largest-pack must not promote ({t:?})");
        assert_eq!(t.scanned_packs, 1, "only the small pack should be scanned");
        assert!(t.eligible_pack_bytes < bloated_len / 2);
        assert!(
            c.path()
                .join(".git/objects/pack")
                .join(bloated_pack.file_name().ok_or("name")?)
                .exists(),
            "largest pack must stay preserved"
        );
        fsck(c.path())?;
    }

    // 2. `.keep` marker on the bloated pack: NEVER inspected, NO promotion, preserved intact!
    {
        let c = tempfile::tempdir()?;
        copy_dir_recursive(root, c.path())?;
        let keep = c.path().join(".git/objects/pack").join(
            bloated_pack
                .with_extension("keep")
                .file_name()
                .ok_or("keep")?,
        );
        fs::write(&keep, b"pinned\n")?;
        reset_repack_bloat_telemetry();
        Repository::discover(c.path())?.repack(RepackOptions {
            all: true,
            delete: true,
            ..Default::default()
        })?;
        let t = last_repack_bloat_telemetry();
        assert!(!t.promoted, ".keep pack must not trigger promotion ({t:?})");
        assert_eq!(t.scanned_packs, 1);
        assert!(keep.exists());
        fsck(c.path())?;
    }

    // 3. `--keep-pack=<name>` on the bloated pack: NEVER inspected, NO promotion!
    {
        let c = tempfile::tempdir()?;
        copy_dir_recursive(root, c.path())?;
        reset_repack_bloat_telemetry();
        Repository::discover(c.path())?.repack_with_kept(
            RepackOptions {
                all: true,
                delete: true,
                ..Default::default()
            },
            &[bloated_name],
        )?;
        let t = last_repack_bloat_telemetry();
        assert!(
            !t.promoted,
            "--keep-pack must not trigger promotion ({t:?})"
        );
        assert_eq!(t.scanned_packs, 1);
        fsck(c.path())?;
    }

    // 4. Cruft pack (`.mtimes` sidecar) containing bloated unreachable objects:
    //    ordinary `gc` preserves cruft pack and NEVER inspects it!
    {
        let c = tempfile::tempdir()?;
        let croot = c.path();
        build_bloated_undeltified_repo(croot, "sha1", "refs/heads/tmp-cruft", 10)?;
        // Delete branch & reflog so the 10 bloated commits become unreachable, then pack as cruft!
        git(croot, &["branch", "-D", "tmp-cruft"])?;
        git(
            croot,
            &[
                "reflog",
                "expire",
                "--expire=now",
                "--expire-unreachable=now",
                "--all",
            ],
        )?;
        git(croot, &["repack", "--cruft", "-d", "-q", "--window=0"])?;
        assert!(
            !pack_files_with_ext(croot, "mtimes")?.is_empty(),
            "expected .mtimes cruft pack"
        );
        git(croot, &["config", "rgit.repackAutoBloatMinBytes", "64k"])?;

        reset_repack_bloat_telemetry();
        Repository::discover(croot)?.gc_with_options(GcOptions {
            prune: Prune::No,
            ..Default::default()
        })?;
        let t = last_repack_bloat_telemetry();
        assert!(
            !t.promoted,
            "cruft .mtimes pack must NEVER be inspected or trigger promotion ({t:?})"
        );
        assert!(t.eligible_pack_bytes < 64 * 1024);
        fsck(croot)?;
    }
    Ok(())
}

#[test]
fn auto_bloat_cruft_midx_bitmap_and_thread_determinism() -> Result {
    let base = tempfile::tempdir()?;
    build_bloated_undeltified_repo(base.path(), "sha1", "refs/heads/main", 14)?;
    // Add an unreachable loose blob so `--cruft` writes BOTH a main pack and a cruft `.mtimes` pack!
    fs::write(base.path().join("orphan.txt"), b"orphan cruft object\n")?;
    let orphan_out = git(base.path(), &["hash-object", "-w", "orphan.txt"])?;
    assert!(orphan_out.status.success());
    fs::remove_file(base.path().join("orphan.txt"))?;
    git(
        base.path(),
        &["config", "rgit.repackAutoBloatMinBytes", "64k"],
    )?;

    let before_bytes = total_pack_bytes(base.path())?;

    // 1. `--cruft` + MIDX + bitmaps auto-promotes on Run #1 and is idempotent on Run #2!
    {
        let c = tempfile::tempdir()?;
        copy_dir_recursive(base.path(), c.path())?;
        reset_repack_bloat_telemetry();
        Repository::discover(c.path())?.gc_with_options(GcOptions {
            prune: Prune::No,
            cruft: Some(true),
            ..Default::default()
        })?;
        assert!(last_repack_bloat_telemetry().promoted);
        assert!(total_pack_bytes(c.path())? * 4 < before_bytes);
        assert!(!pack_files_with_ext(c.path(), "mtimes")?.is_empty());
        git(c.path(), &["multi-pack-index", "verify"])?;
        git(c.path(), &["rev-list", "--test-bitmap", "HEAD"])?;
        fsck(c.path())?;

        // Run #2 must NOT re-promote!
        reset_repack_bloat_telemetry();
        Repository::discover(c.path())?.gc_with_options(GcOptions {
            prune: Prune::No,
            cruft: Some(true),
            ..Default::default()
        })?;
        let t2 = last_repack_bloat_telemetry();
        assert!(!t2.promoted, "cruft gc Run #2 must not re-promote ({t2:?})");
        fsck(c.path())?;
    }

    // 2. Byte-identical determinism between `pack.threads=1` and `pack.threads=4` under `auto`!
    for hash in HASHES {
        let src = tempfile::tempdir()?;
        build_bloated_undeltified_repo(src.path(), hash, "refs/heads/main", 14)?;
        git(
            src.path(),
            &["config", "rgit.repackAutoBloatMinBytes", "64k"],
        )?;

        let d1 = tempfile::tempdir()?;
        let d4 = tempfile::tempdir()?;
        copy_dir_recursive(src.path(), d1.path())?;
        copy_dir_recursive(src.path(), d4.path())?;
        git(d1.path(), &["config", "pack.threads", "1"])?;
        git(d4.path(), &["config", "pack.threads", "4"])?;

        Repository::discover(d1.path())?.repack(RepackOptions {
            all: true,
            delete: true,
            ..Default::default()
        })?;
        Repository::discover(d4.path())?.repack(RepackOptions {
            all: true,
            delete: true,
            ..Default::default()
        })?;

        assert_eq!(
            pack_dir_snapshot(d1.path())?,
            pack_dir_snapshot(d4.path())?,
            "{hash}: auto-promoted repack differed between threads=1 and threads=4"
        );
        assert_eq!(
            fs::read(d1.path().join(".git/objects/info/rgit-repack-planned"))?,
            fs::read(d4.path().join(".git/objects/info/rgit-repack-planned"))?,
            "{hash}: planned-packs stamp differed between threads=1 and threads=4"
        );
        fsck(d1.path())?;
    }
    Ok(())
}

#[test]
fn auto_bloat_corrupt_planned_stamp_fails_open_and_corrupt_pack_still_rejected() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    build_bloated_undeltified_repo(root, "sha1", "refs/heads/main", 10)?;
    git(root, &["config", "rgit.repackAutoBloatMinBytes", "64k"])?;

    // Corrupt planned-packs stamp must fail open (treated as absent), still allowing auto-promotion!
    let info_dir = root.join(".git/objects/info");
    fs::create_dir_all(&info_dir)?;
    fs::write(info_dir.join("rgit-repack-planned"), b"CORRUPT-GARBAGE")?;

    reset_repack_bloat_telemetry();
    Repository::discover(root)?.repack(RepackOptions {
        all: true,
        delete: true,
        ..Default::default()
    })?;
    assert!(last_repack_bloat_telemetry().promoted);
    fsck(root)?;

    // Corrupt pack payload under `rgit.repackPlanner=auto` (deferred trailer check) MUST be rejected!
    let pack_path = pack_files_with_ext(root, "pack")?
        .into_iter()
        .next()
        .ok_or("pack")?;
    let mut bytes = fs::read(&pack_path)?;
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xAA;
    let mut perms = fs::metadata(&pack_path)?.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    fs::set_permissions(&pack_path, perms)?;
    fs::write(&pack_path, &bytes)?;

    assert!(
        Repository::discover(root)?
            .repack(RepackOptions {
                all: true,
                delete: true,
                ..Default::default()
            })
            .is_err(),
        "corrupt pack MUST be rejected under default rgit.repackPlanner=auto"
    );
    Ok(())
}
