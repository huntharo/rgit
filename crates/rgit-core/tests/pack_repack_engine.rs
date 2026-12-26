//! Layer 2 integration tests for the hierarchical repack engine:
//! - SHA-1 & SHA-256 `repack -a -d -f` and `gc --aggressive`
//! - `pack.threads=1` == `pack.threads=4` byte-identical `.pack`/`.idx`/`.rev` determinism
//! - `HEAD` & `HEAD~32` delta depth enforcement verified by C Git `verify-pack -v`
//! - `--max-pack-size` (`encode_split`) self-contained hierarchical split packs
//! - Corruption-safe raw-copy bypass under `read_checked_trailers` (raw flip AND forged CRC/trailer)
//! - Forced 64-bit `.idx` v2 large-offset slot-ordering byte-identical parity with C Git
//! - `.keep` preservation, default reuse invariance (no auto-bloat promotion), and fail-closed config

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
};

use rgit_core::{
    Repository,
    maintenance::{GcOptions, RepackOptions, pack_plumbing::index_pack_file_with_options},
    store::{hotpath_counters, reset_hotpath_counters},
};

use crate::common::{Result, fsck, git, git_command};

const HASHES: [&str; 2] = ["sha1", "sha256"];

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

fn list_pack_dir_names(root: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    let dir = root.join(".git/objects/pack");
    if dir.exists() {
        for entry in fs::read_dir(dir)? {
            names.push(entry?.file_name().to_string_lossy().into_owned());
        }
    }
    names.sort_unstable();
    Ok(names)
}

fn all_oids(root: &Path) -> Result<BTreeSet<String>> {
    let out = git(
        root,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ],
    )?;
    Ok(String::from_utf8(out.stdout)?
        .lines()
        .map(str::to_owned)
        .collect())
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

/// Parse `git verify-pack -v <idx>` into `oid -> (kind, depth)` and assert exit 0.
fn verify_pack_depths(root: &Path, idx: &Path) -> Result<BTreeMap<String, (String, u8)>> {
    let out = git(
        root,
        &["verify-pack", "-v", idx.to_str().ok_or("non-utf8 idx")?],
    )?;
    let stdout = String::from_utf8(out.stdout)?;
    let mut map = BTreeMap::new();
    for line in stdout.lines() {
        if line.starts_with("non delta:")
            || line.starts_with("chain length")
            || line.contains(": ok")
        {
            continue;
        }
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 5
            && (cols[1] == "commit" || cols[1] == "tree" || cols[1] == "blob" || cols[1] == "tag")
        {
            let depth = if cols.len() >= 6 {
                cols[5].parse::<u8>().unwrap_or(0)
            } else {
                0
            };
            map.insert(cols[0].to_owned(), (cols[1].to_owned(), depth));
        }
    }
    Ok(map)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &to)?;
        } else {
            fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

fn build_multi_branch_stream(commits: usize) -> String {
    let mut s = String::new();
    let template: String = (0..120)
        .map(|i| format!("line-{i:04}-payload-content-for-delta-compression\n"))
        .collect();
    let shared_blob = format!("{template}shared-across-branches-and-paths\n");

    for i in 0..commits {
        let branch = if i % 7 == 0 && i > 0 {
            "refs/heads/side"
        } else {
            "refs/heads/main"
        };
        s.push_str(&format!(
            "commit {branch}\n{}committer Dev <dev@example.org> {} +0000\ndata 8\nmsg{i:05}\n",
            if i == 0 { "mark :1\n" } else { "" },
            1_700_000_000 + i * 30
        ));
        if branch == "refs/heads/side" && i == 7 {
            s.push_str("from :1\n");
        }
        let f_idx = i % 8;
        let body = format!("{template}file={f_idx} rev={i}\n");
        s.push_str(&format!(
            "M 100644 inline src/mod_{f_idx}.rs\ndata {}\n{body}\n",
            body.len()
        ));
        // Versioned directory paths (Tier 2 version-normalized grouping)
        if i % 5 == 0 {
            let vbody = format!("{template}version=1.{i}.0\n");
            s.push_str(&format!(
                "M 100644 inline releases/v1.{i}.0/manifest.yaml\ndata {}\n{vbody}\n",
                vbody.len()
            ));
        }
        // Identical blob placed at two paths on the same commit (tests deterministic path tie-break)
        if i == 0 || i == commits / 2 {
            s.push_str(&format!(
                "M 100644 inline dup/a_{i}.txt\ndata {}\n{shared_blob}\n",
                shared_blob.len()
            ));
            s.push_str(&format!(
                "M 100644 inline dup/z_{i}.txt\ndata {}\n{shared_blob}\n",
                shared_blob.len()
            ));
        }
        // Cross-path near-duplicate for Stage 4
        if i == 10 {
            let copy = format!("{template}cross-path-copy-delta-target\n");
            s.push_str(&format!(
                "M 100644 inline archive/snapshot.txt\ndata {}\n{copy}\n",
                copy.len()
            ));
        }
        // Revert-style identical root tree with a different parent tree (pinned regression
        // for sequential vs parallel Stage 1b `diff_trees_history` parity).
        if i == 150 || i == 152 {
            let rev_body = format!("{template}pinned-revert-state\n");
            s.push_str(&format!(
                "M 100644 inline src/mod_0.rs\ndata {}\n{rev_body}\n",
                rev_body.len()
            ));
        }
    }
    s
}

#[test]
fn repack_no_reuse_delta_sha1_and_sha256_enforces_depths_and_c_git_verify() -> Result {
    let stream = build_multi_branch_stream(60);
    for hash in HASHES {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        run_fast_import(root, hash, &stream)?;
        let before_oids = all_oids(root)?;

        let repo = Repository::discover(root)?;
        repo.repack(RepackOptions {
            all: true,
            delete: true,
            no_reuse_delta: true,
            ..Default::default()
        })?;

        fsck(root)?;
        let after_oids = all_oids(root)?;
        assert_eq!(before_oids, after_oids, "{hash}: OID set changed");

        let idxs = pack_files_with_ext(root, "idx")?;
        assert_eq!(idxs.len(), 1, "{hash}: expected single pack");
        let depths = verify_pack_depths(root, &idxs[0])?;
        assert_eq!(depths.len(), after_oids.len());
        let max_depth = depths.values().map(|&(_, d)| d).max().unwrap_or(0);
        assert!(max_depth <= 40, "{hash}: max_depth {max_depth} > 40");

        // Verify HEAD trees have depth == 0 and HEAD blobs have depth <= 1.
        let head_tree_out = git(root, &["ls-tree", "-r", "-t", "HEAD"])?;
        for line in String::from_utf8(head_tree_out.stdout)?.lines() {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() >= 3 {
                let kind = cols[1];
                let oid = cols[2];
                if let Some((_, depth)) = depths.get(oid) {
                    if kind == "tree" {
                        assert_eq!(*depth, 0, "{hash}: HEAD subtree {oid} depth={depth}");
                    } else if kind == "blob" {
                        assert!(*depth <= 1, "{hash}: HEAD blob {oid} depth={depth}");
                    }
                }
            }
        }
        let root_tree = String::from_utf8(git(root, &["rev-parse", "HEAD^{tree}"])?.stdout)?
            .trim()
            .to_owned();
        assert_eq!(
            depths.get(&root_tree).map(|&(_, d)| d),
            Some(0),
            "{hash}: HEAD root tree depth > 0"
        );

        // Verify regular blobs touched in HEAD..HEAD~31 (first-parent) have depth <= 2.
        let recent_commits = String::from_utf8(
            git(root, &["rev-list", "--first-parent", "-n", "32", "HEAD"])?.stdout,
        )?;
        let commits: Vec<&str> = recent_commits.lines().collect();
        for pair in commits.windows(2) {
            let diff = String::from_utf8(
                git(
                    root,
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
                    let mode_old = &cols[0][1..];
                    let mode_new = cols[1];
                    let oid_old = cols[2];
                    let oid_new = cols[3];
                    if matches!(mode_old, "100644" | "100755")
                        && let Some((_, d)) = depths.get(oid_old)
                    {
                        assert!(*d <= 2, "{hash}: recent old blob {oid_old} depth={d} > 2");
                    }
                    if matches!(mode_new, "100644" | "100755")
                        && let Some((_, d)) = depths.get(oid_new)
                    {
                        assert!(*d <= 2, "{hash}: recent new blob {oid_new} depth={d} > 2");
                    }
                }
            }
        }

        // Verify no stray temp dirs/files remain.
        for name in list_pack_dir_names(root)? {
            assert!(
                !name.starts_with(".rgit-"),
                "{hash}: leaked temp entry {name}"
            );
        }
    }
    Ok(())
}

#[test]
fn repack_deterministic_byte_identical_across_thread_counts() -> Result {
    // 320 commits crosses both the Stage 1b (>=128 commits) and Stage 3/4 (>=256 objects)
    // parallel execution thresholds.
    let stream = build_multi_branch_stream(320);
    for hash in HASHES {
        let base_dir = tempfile::tempdir()?;
        run_fast_import(base_dir.path(), hash, &stream)?;

        let dir_t1 = tempfile::tempdir()?;
        let dir_t4 = tempfile::tempdir()?;
        copy_dir_recursive(base_dir.path(), dir_t1.path())?;
        copy_dir_recursive(base_dir.path(), dir_t4.path())?;

        git(dir_t1.path(), &["config", "pack.threads", "1"])?;
        git(dir_t4.path(), &["config", "pack.threads", "4"])?;

        let opts = RepackOptions {
            all: true,
            delete: true,
            no_reuse_delta: true,
            ..Default::default()
        };
        Repository::discover(dir_t1.path())?.repack(opts)?;
        Repository::discover(dir_t4.path())?.repack(opts)?;

        fsck(dir_t1.path())?;
        fsck(dir_t4.path())?;

        let names_t1 = list_pack_dir_names(dir_t1.path())?;
        let names_t4 = list_pack_dir_names(dir_t4.path())?;
        assert_eq!(
            names_t1, names_t4,
            "{hash}: pack filenames differ between threads=1 and threads=4"
        );
        assert!(
            names_t1.iter().any(|n| n.ends_with(".pack")),
            "{hash}: missing .pack"
        );
        for name in &names_t1 {
            let b1 = fs::read(dir_t1.path().join(".git/objects/pack").join(name))?;
            let b4 = fs::read(dir_t4.path().join(".git/objects/pack").join(name))?;
            assert_eq!(
                b1, b4,
                "{hash}: {name} bytes differ between pack.threads=1 and pack.threads=4"
            );
        }
    }
    Ok(())
}

#[test]
fn repack_split_max_pack_size_self_contained_sha1_and_sha256() -> Result {
    // Build incompressible pseudo-random chunks + delta-chained text files so total pack
    // output exceeds 2 MiB and forces multiple split packs across active delta chains.
    let mut rng = 0x9e37_79b9_7f4a_7c15u64;
    let mut next_byte = || -> u8 {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng & 0xFF) as u8
    };

    for hash in HASHES {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
        git(root, &["config", "gc.auto", "0"])?;
        git(root, &["config", "maintenance.auto", "false"])?;

        // Build 10 revisions of `large_chain.bin` sharing a 600 KiB incompressible prefix
        // plus unique 180 KiB incompressible tails so the single planned delta chain
        // (~2.4 MiB compressed) MUST cross the 1 MiB split-pack boundary, forcing both
        // in-pack OFS_DELTA emission and cross-pack depth-0 base promotion.
        let mut shared_prefix = vec![0u8; 600 * 1024];
        for b in &mut shared_prefix {
            *b = next_byte();
        }
        let mut chain_blob_oids = BTreeSet::new();
        for rev in 0..10usize {
            let mut body = shared_prefix.clone();
            body.reserve(180 * 1024);
            for _ in 0..(180 * 1024) {
                body.push(next_byte());
            }
            fs::write(root.join("large_chain.bin"), &body)?;
            git(root, &["add", "large_chain.bin"])?;
            git(root, &["commit", "-qm", &format!("chain rev {rev}")])?;
            let blob_oid =
                String::from_utf8(git(root, &["rev-parse", "HEAD:large_chain.bin"])?.stdout)?
                    .trim()
                    .to_owned();
            chain_blob_oids.insert(blob_oid);
        }
        assert_eq!(chain_blob_oids.len(), 10);

        let before_oids = all_oids(root)?;
        for no_reuse_delta in [true, false] {
            let repo = Repository::discover(root)?;
            repo.repack(RepackOptions {
                all: true,
                delete: true,
                no_reuse_delta,
                max_pack_size: Some(1024 * 1024),
                ..Default::default()
            })?;

            let packs = pack_files_with_ext(root, "pack")?;
            let idxs = pack_files_with_ext(root, "idx")?;
            assert!(
                packs.len() >= 3,
                "{hash} (f={no_reuse_delta}): expected >=3 split packs, got {}",
                packs.len()
            );
            assert_eq!(packs.len(), idxs.len());
            let mut chain_packs_seen = BTreeSet::new();
            let mut chain_base_packs = BTreeSet::new();
            let mut chain_in_pack_deltas = 0usize;
            let mut found_chain_oids = BTreeSet::new();
            for (pack_i, idx) in idxs.iter().enumerate() {
                let depths = verify_pack_depths(root, idx)?;
                assert!(
                    depths.values().all(|&(_, d)| d <= 40),
                    "{hash}: split pack exceeded max depth 40"
                );
                for (oid, &(_, d)) in &depths {
                    if chain_blob_oids.contains(oid) {
                        found_chain_oids.insert(oid.clone());
                        chain_packs_seen.insert(pack_i);
                        if d == 0 {
                            chain_base_packs.insert(pack_i);
                        } else {
                            chain_in_pack_deltas += 1;
                        }
                    }
                }
            }
            assert_eq!(
                found_chain_oids, chain_blob_oids,
                "{hash} (f={no_reuse_delta}): missing chain blob OIDs across split packs"
            );
            assert!(
                chain_packs_seen.len() >= 2,
                "{hash} (f={no_reuse_delta}): large_chain.bin did not span >=2 split packs ({chain_packs_seen:?})"
            );
            assert!(
                chain_in_pack_deltas >= 1,
                "{hash} (f={no_reuse_delta}): expected >=1 in-pack delta in large_chain.bin split packs"
            );
            assert!(
                chain_base_packs.len() >= 2,
                "{hash} (f={no_reuse_delta}): expected >=2 split packs with depth-0 promoted bases for large_chain.bin ({chain_base_packs:?})"
            );
            fsck(root)?;
            assert_eq!(all_oids(root)?, before_oids);
            for name in list_pack_dir_names(root)? {
                assert!(
                    !name.starts_with(".rgit-"),
                    "{hash}: leaked temp entry {name} after split repack"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn repack_corrupt_raw_copy_bypass_rejected_under_checked_trailers() -> Result {
    for hash in HASHES {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
        git(root, &["config", "gc.auto", "0"])?;
        git(root, &["config", "maintenance.auto", "false"])?;

        // Create a `.png` file (triggers `is_already_compressed_ext` raw-copy bypass in
        // `encode_singleton`) plus a normal text file.
        let mut png_bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        for i in 0..4096u32 {
            png_bytes.extend_from_slice(&i.wrapping_mul(2_654_435_761).to_le_bytes());
        }
        fs::write(root.join("icon.png"), &png_bytes)?;
        fs::write(root.join("readme.txt"), b"hello world\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "add png"])?;
        git(root, &["repack", "-adq"])?;

        let png_oid = String::from_utf8(git(root, &["rev-parse", "HEAD:icon.png"])?.stdout)?
            .trim()
            .to_owned();
        let packs = pack_files_with_ext(root, "pack")?;
        assert_eq!(packs.len(), 1);
        let orig_pack_path = &packs[0];
        let orig_idx_path = orig_pack_path.with_extension("idx");
        let orig_pack_bytes = fs::read(orig_pack_path)?;
        let orig_idx_bytes = fs::read(&orig_idx_path)?;

        // Locate the `.png` record offset from `git verify-pack -v`.
        let vp = String::from_utf8(
            git(
                root,
                &["verify-pack", "-v", orig_idx_path.to_str().ok_or("idx")?],
            )?
            .stdout,
        )?;
        let mut png_offset: Option<usize> = None;
        let mut next_offset: Option<usize> = None;
        let mut all_offsets: Vec<(usize, String)> = Vec::new();
        for line in vp.lines() {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() >= 5 && matches!(cols[1], "commit" | "tree" | "blob" | "tag") {
                let off: usize = cols[4].parse()?;
                all_offsets.push((off, cols[0].to_owned()));
            }
        }
        all_offsets.sort_unstable_by_key(|&(o, _)| o);
        let hash_len = if hash == "sha1" { 20usize } else { 32usize };
        for (pos, (off, oid)) in all_offsets.iter().enumerate() {
            if oid == &png_oid {
                png_offset = Some(*off);
                next_offset = Some(
                    all_offsets
                        .get(pos + 1)
                        .map_or(orig_pack_bytes.len() - hash_len, |&(no, _)| no),
                );
                break;
            }
        }
        let rec_start = png_offset.ok_or("png offset not found")?;
        let rec_end = next_offset.ok_or("next offset not found")?;

        // Case 1: Flip a byte inside the `.png` record payload without fixing CRC/trailer.
        let mut tampered = orig_pack_bytes.clone();
        let mid = (rec_start + rec_end) / 2;
        tampered[mid] ^= 0x55;
        let mut perms = fs::metadata(orig_pack_path)?.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        fs::set_permissions(orig_pack_path, perms)?;
        fs::write(orig_pack_path, &tampered)?;

        let err1 = Repository::discover(root)?.repack(RepackOptions {
            all: true,
            delete: true,
            no_reuse_delta: true,
            ..Default::default()
        });
        assert!(
            err1.is_err(),
            "{hash}: corrupt .png pack must be rejected under repack -f"
        );

        // Case 2 (stronger): Re-compress tampered raw `.png` bytes into a VALID zlib stream
        // of the EXACT same uncompressed length, update `.pack` trailer checksum AND `.idx`
        // CRC + checksum so `read_checked_trailers` passes completely — ONLY cryptographic
        // OID verification inside `read_raw_base_zlib` can reject it!
        let mut forged_raw = png_bytes.clone();
        forged_raw[16] ^= 0xFF;
        // Re-encode the pack record header (skipping varint header from original record).
        let mut hdr_end = rec_start;
        while (orig_pack_bytes[hdr_end] & 0x80) != 0 {
            hdr_end += 1;
        }
        hdr_end += 1;
        let header_slice = &orig_pack_bytes[rec_start..hdr_end];
        let mut deflater = zlib_rs::Deflate::new(6, true, 15);
        let mut forged_zlib = Vec::new();
        let mut scratch = vec![0u8; 64 * 1024];
        // Compress forged_raw with zlib_rs.
        let mut input = forged_raw.as_slice();
        loop {
            let before_in = deflater.total_in();
            let before_out = deflater.total_out();
            let flush = if input.is_empty() {
                zlib_rs::DeflateFlush::Finish
            } else {
                zlib_rs::DeflateFlush::NoFlush
            };
            let status = deflater.compress(input, &mut scratch, flush);
            let consumed = (deflater.total_in() - before_in) as usize;
            let produced = (deflater.total_out() - before_out) as usize;
            input = &input[consumed..];
            forged_zlib.extend_from_slice(&scratch[..produced]);
            if matches!(status, Ok(zlib_rs::Status::StreamEnd)) {
                break;
            }
        }

        // Only if forged_zlib length differs, adjust subsequent offsets in `.idx`!
        let delta_len = forged_zlib.len() as isize - (rec_end - hdr_end) as isize;
        let mut forged_pack = Vec::new();
        forged_pack.extend_from_slice(&orig_pack_bytes[..rec_start]);
        forged_pack.extend_from_slice(header_slice);
        forged_pack.extend_from_slice(&forged_zlib);
        forged_pack.extend_from_slice(&orig_pack_bytes[rec_end..orig_pack_bytes.len() - hash_len]);

        let compute_digest = |data: &[u8]| -> Result<Vec<u8>> {
            use sha2::Digest as _;
            if hash == "sha1" {
                let mut h = sha1dc::Hasher::new();
                h.update(data);
                Ok(h.finalize()
                    .map_err(|_| "sha1dc collision")?
                    .as_bytes()
                    .to_vec())
            } else {
                let mut h = sha2::Sha256::new();
                h.update(data);
                Ok(h.finalize().to_vec())
            }
        };
        let new_pack_hash = compute_digest(&forged_pack)?;
        forged_pack.extend_from_slice(&new_pack_hash);

        // Rebuild `.idx` with the forged CRC, adjusted offsets, new pack hash, and valid idx checksum!
        let mut forged_idx = orig_idx_bytes.clone();
        let n_objs = u32::from_be_bytes(forged_idx[8 + 255 * 4..8 + 256 * 4].try_into()?) as usize;
        let oids_start = 8 + 256 * 4;
        let crc_start = oids_start + n_objs * hash_len;
        let off_start = crc_start + n_objs * 4;
        let trailer_start = off_start + n_objs * 4;

        let mut new_crc = crc32fast::Hasher::new();
        new_crc.update(header_slice);
        new_crc.update(&forged_zlib);
        let forged_crc = new_crc.finalize();

        for i in 0..n_objs {
            let off_pos = off_start + i * 4;
            let old_off = u32::from_be_bytes(forged_idx[off_pos..off_pos + 4].try_into()?) as usize;
            if old_off == rec_start {
                let crc_pos = crc_start + i * 4;
                forged_idx[crc_pos..crc_pos + 4].copy_from_slice(&forged_crc.to_be_bytes());
            } else if old_off > rec_start {
                let new_off = (old_off as isize + delta_len) as u32;
                forged_idx[off_pos..off_pos + 4].copy_from_slice(&new_off.to_be_bytes());
            }
        }
        forged_idx[trailer_start..trailer_start + hash_len].copy_from_slice(&new_pack_hash);
        let new_idx_hash = compute_digest(&forged_idx[..trailer_start + hash_len])?;
        forged_idx[trailer_start + hash_len..trailer_start + 2 * hash_len]
            .copy_from_slice(&new_idx_hash);

        let mut idx_perms = fs::metadata(&orig_idx_path)?.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        idx_perms.set_readonly(false);
        fs::set_permissions(&orig_idx_path, idx_perms)?;
        fs::write(orig_pack_path, &forged_pack)?;
        fs::write(&orig_idx_path, &forged_idx)?;

        let err2 = Repository::discover(root)?.repack(RepackOptions {
            all: true,
            delete: true,
            no_reuse_delta: true,
            ..Default::default()
        });
        assert!(
            err2.is_err(),
            "{hash}: forged-CRC + forged-trailer corrupt .png pack MUST be rejected by OID verification on raw-copy bypass!"
        );
        // Ensure the original tampered pack was not deleted/replaced and no temp dirs leaked.
        assert_eq!(pack_files_with_ext(root, "pack")?.len(), 1);
        for name in list_pack_dir_names(root)? {
            assert!(!name.starts_with(".rgit-"), "{hash}: leaked {name}");
        }
    }
    Ok(())
}

#[test]
fn idx_v2_forced_large_offset_64bit_slot_order_matches_c_git() -> Result {
    // Matches Track A's forced-overflow `.idx` check: emit a pack whose physical order differs
    // from OID order, generate v2 `.idx` with offset limit 4096 (forcing 64-bit large-offset
    // table entries for offsets > 4096), and assert byte-for-byte parity with C Git!
    let stream = build_multi_branch_stream(45);
    for hash in HASHES {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        run_fast_import(root, hash, &stream)?;
        Repository::discover(root)?.repack(RepackOptions {
            all: true,
            delete: true,
            no_reuse_delta: true,
            ..Default::default()
        })?;

        let packs = pack_files_with_ext(root, "pack")?;
        assert_eq!(packs.len(), 1);
        let pack_path = &packs[0];
        let pack_len = fs::metadata(pack_path)?.len();
        assert!(
            pack_len > 8192,
            "{hash}: pack must exceed 4096 bytes to exercise 64-bit large-offset table (got {pack_len})"
        );

        let work = tempfile::tempdir()?;
        let pack_copy_rgit = work.path().join("rgit.pack");
        let pack_copy_git = work.path().join("cgit.pack");
        let idx_rgit = work.path().join("rgit.idx");
        let idx_git = work.path().join("cgit.idx");
        fs::copy(pack_path, &pack_copy_rgit)?;
        fs::copy(pack_path, &pack_copy_git)?;

        let repo = Repository::discover(root)?;
        index_pack_file_with_options(
            Some(&repo),
            &pack_copy_rgit,
            &idx_rgit,
            true,
            Some(4096),
            false,
        )?;
        git(
            root,
            &[
                "index-pack",
                "--strict",
                "--index-version=2,4096",
                "-o",
                idx_git.to_str().ok_or("git idx")?,
                pack_copy_git.to_str().ok_or("git pack")?,
            ],
        )?;

        let rgit_bytes = fs::read(&idx_rgit)?;
        let cgit_bytes = fs::read(&idx_git)?;
        assert_eq!(
            rgit_bytes, cgit_bytes,
            "{hash}: forced 64-bit large-offset .idx differs from C Git"
        );

        // Verify the 64-bit large-offset table is genuinely populated and slot indices are
        // strictly sequential (0, 1, 2, ...) in OID order.
        let hash_len = if hash == "sha1" { 20usize } else { 32usize };
        let n_objs = u32::from_be_bytes(rgit_bytes[8 + 255 * 4..8 + 256 * 4].try_into()?) as usize;
        let off32_start = 8 + 256 * 4 + n_objs * hash_len + n_objs * 4;
        let off64_start = off32_start + n_objs * 4;
        let mut expected_slot = 0u32;
        for i in 0..n_objs {
            let v = u32::from_be_bytes(
                rgit_bytes[off32_start + i * 4..off32_start + (i + 1) * 4].try_into()?,
            );
            if (v & 0x8000_0000) != 0 {
                let slot = v & 0x7FFF_FFFF;
                assert_eq!(
                    slot, expected_slot,
                    "{hash}: non-monotonic 64-bit slot order"
                );
                let o64_pos = off64_start + (slot as usize) * 8;
                let off64 = u64::from_be_bytes(rgit_bytes[o64_pos..o64_pos + 8].try_into()?);
                assert!(off64 > 4096, "{hash}: large offset {off64} <= 4096");
                expected_slot += 1;
            }
        }
        assert!(
            expected_slot >= 5,
            "{hash}: expected >=5 large-offset entries, got {expected_slot}"
        );

        // Verify C Git `verify-pack -v` accepts the forced 64-bit `.idx`.
        git(
            root,
            &["verify-pack", "-v", idx_rgit.to_str().ok_or("rgit idx")?],
        )?;
    }
    Ok(())
}

#[test]
fn repack_preserves_keep_packs_default_reuse_gc_aggressive_and_bad_config() -> Result {
    let stream = build_multi_branch_stream(30);
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    run_fast_import(root, "sha1", &stream)?;
    git(root, &["repack", "-adq"])?;

    // 1. Ordinary `repack -a -d` (without -f / --aggressive) must keep reuse intact (no PR 3 bloat promotion).
    {
        let repo = Repository::discover(root)?;
        reset_hotpath_counters();
        repo.repack(RepackOptions {
            all: true,
            delete: true,
            ..Default::default()
        })?;
        let work = hotpath_counters();
        assert_eq!(
            work.packed_objects, 0,
            "ordinary repack -a -d must retain/reuse existing pack without recomputing"
        );
    }

    // 2. `.keep` pack is preserved even under `repack -a -d -f`.
    let orig_pack = pack_files_with_ext(root, "pack")?
        .into_iter()
        .next()
        .ok_or("missing pack")?;
    let keep_path = orig_pack.with_extension("keep");
    fs::write(&keep_path, b"keep this pack\n")?;
    fs::write(root.join("extra.txt"), b"new loose file\n")?;
    git(root, &["add", "extra.txt"])?;
    git(root, &["commit", "-qm", "after keep"])?;
    Repository::discover(root)?.repack(RepackOptions {
        all: true,
        delete: true,
        no_reuse_delta: true,
        ..Default::default()
    })?;
    assert!(orig_pack.exists(), ".keep pack was deleted under repack -f");
    assert!(keep_path.exists(), ".keep marker was removed");
    assert_eq!(pack_files_with_ext(root, "pack")?.len(), 2);
    fsck(root)?;
    fs::remove_file(&keep_path)?;

    // 3. `gc --aggressive` exercises the hierarchical planner cleanly.
    Repository::discover(root)?.gc_with_options(GcOptions {
        aggressive: true,
        ..Default::default()
    })?;
    fsck(root)?;
    for idx in pack_files_with_ext(root, "idx")? {
        let depths = verify_pack_depths(root, &idx)?;
        assert!(depths.values().all(|&(_, d)| d <= 40));
    }

    // 4. Invalid config fails closed before modifying pack dir.
    let before_names = list_pack_dir_names(root)?;
    for (key, bad_val) in [
        ("pack.threads", "notanumber"),
        ("repack.plannerMemoryLimit", "bogus"),
        ("pack.windowMemory", "nope"),
    ] {
        git(root, &["config", key, bad_val])?;
        let res = Repository::discover(root)?.repack(RepackOptions {
            all: true,
            delete: true,
            no_reuse_delta: true,
            ..Default::default()
        });
        assert!(
            res.is_err(),
            "expected invalid {key}={bad_val} to fail closed"
        );
        assert_eq!(list_pack_dir_names(root)?, before_names);
        git(root, &["config", "--unset", key])?;
    }
    Ok(())
}

#[test]
fn repack_multipack_duplicate_media_blob_deterministic_across_threads() -> Result {
    for hash in HASHES {
        let base_dir = tempfile::tempdir()?;
        let root = base_dir.path();
        git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
        git(root, &["config", "gc.auto", "0"])?;
        git(root, &["config", "maintenance.auto", "false"])?;

        // Write compressible payloads with `.png` media extensions so zlib level 1 vs level 9
        // produces distinct physical raw zlib streams in different packs.
        for i in 0..8usize {
            let body: String = (0..250)
                .map(|line| format!("media-{i:02}-row-{line:03}-compressible-pattern-abc123\n"))
                .collect();
            fs::write(root.join(format!("asset_{i:02}.png")), body)?;
        }
        for i in 0..16usize {
            fs::write(
                root.join(format!("doc_{i:02}.txt")),
                format!("document {i} initial content\n").repeat(64),
            )?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "pack1"])?;
        git(
            root,
            &["-c", "pack.compression=1", "repack", "-a", "-d", "-q"],
        )?;

        // Build a second pack containing duplicate copies of the exact same objects at zlib level 9.
        let oids_raw = git(root, &["rev-list", "--objects", "--all"])?;
        let pack_prefix = root.join(".git/objects/pack/pack");
        let mut child = git_command(root)
            .args(["-c", "pack.compression=9", "pack-objects", "-q"])
            .arg(&pack_prefix)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .as_mut()
            .ok_or("missing stdin")?
            .write_all(&oids_raw.stdout)?;
        let out = child.wait_with_output()?;
        assert!(
            out.status.success(),
            "{hash}: git pack-objects failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        // Add a third pack with extra objects so work-stealing workers probe packs in
        // different orders, and write a MIDX (used by main session, dropped on workers).
        for rev in 0..12usize {
            fs::write(
                root.join(format!("extra_{rev:02}.txt")),
                format!("extra pack3 revision {rev}\n").repeat(48),
            )?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", &format!("pack3 rev {rev}")])?;
        }
        git(root, &["repack", "-d", "-q"])?;
        git(root, &["multi-pack-index", "write"])?;
        assert!(
            pack_files_with_ext(root, "pack")?.len() >= 3,
            "{hash}: expected >=3 packs"
        );

        let mut outputs: Vec<(Vec<String>, Vec<Vec<u8>>)> = Vec::new();
        for threads in ["1", "4", "4"] {
            let copy = tempfile::tempdir()?;
            copy_dir_recursive(root, copy.path())?;
            git(copy.path(), &["config", "pack.threads", threads])?;
            Repository::discover(copy.path())?.repack(RepackOptions {
                all: true,
                delete: true,
                no_reuse_delta: true,
                write_rev_index: Some(true),
                ..Default::default()
            })?;
            fsck(copy.path())?;
            let names = list_pack_dir_names(copy.path())?;
            let mut blobs = Vec::new();
            for name in &names {
                blobs.push(fs::read(copy.path().join(".git/objects/pack").join(name))?);
            }
            outputs.push((names, blobs));
        }

        assert_eq!(
            outputs[0].0, outputs[1].0,
            "{hash}: pack file names differ between threads=1 and threads=4"
        );
        assert_eq!(
            outputs[0].1, outputs[1].1,
            "{hash}: pack bytes differ between threads=1 and threads=4 on multi-pack duplicate media repo"
        );
        assert_eq!(
            outputs[0].1, outputs[2].1,
            "{hash}: pack bytes differ across repeated threads=4 runs"
        );
    }
    Ok(())
}
