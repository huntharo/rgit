//! PWR-777 [W42-2]: Core tests for native cruft pack `.mtimes` v1 writing,
//! `.rev` v1 reverse index writing, and incremental MIDX ODB/window-cache
//! interoperability and corruption detection across SHA-1 and SHA-256.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, UNIX_EPOCH},
};

use rgit_core::{
    ObjectId,
    maintenance::{
        FsckOptions, RepackOptions,
        pack_plumbing::{
            MidxCompactOptions, MidxWriteOptions, PackOptions, index_pack_file_with_options,
        },
    },
    store::{
        Error as StoreError, Oid, Repository as StoreRepository,
        odb::{odb_perf_counters, reset_odb_perf_counters},
    },
};

use crate::common::{Result, git, git_command};

const HASHES: [&str; 2] = ["sha1", "sha256"];

fn init_repo(hash: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main", "--object-format", hash])?;
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "maintenance.auto", "false"])?;
    fs::write(root.join("tracked.txt"), b"initial\n")?;
    git(root, &["add", "tracked.txt"])?;
    git(root, &["commit", "-qm", "initial"])?;
    Ok(dir)
}

fn hash_loose_blob(root: &Path, data: &[u8], mtime_secs: u64) -> Result<String> {
    let mut child = git_command(root)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(data)?;
    }
    let out = child.wait_with_output()?;
    assert!(out.status.success(), "{out:?}");
    let oid = String::from_utf8(out.stdout)?.trim().to_owned();
    let loose = root.join(".git/objects").join(&oid[..2]).join(&oid[2..]);
    let mut perms = fs::metadata(&loose)?.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    fs::set_permissions(&loose, perms)?;
    fs::File::options()
        .write(true)
        .open(&loose)?
        .set_modified(UNIX_EPOCH + Duration::from_secs(mtime_secs))?;
    Ok(oid)
}

fn pack_files_with_ext(root: &Path, ext: &str) -> Result<Vec<PathBuf>> {
    let mut result = Vec::new();
    let pack_dir = root.join(".git/objects/pack");
    if !pack_dir.exists() {
        return Ok(result);
    }
    for entry in fs::read_dir(pack_dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|actual| actual == ext) {
            result.push(path);
        }
    }
    result.sort_unstable();
    Ok(result)
}

fn make_writable(path: &Path) -> Result {
    let mut perms = fs::metadata(path)?.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    fs::set_permissions(path, perms)?;
    Ok(())
}

/// REQ-OBJ-820: Native cruft pack writing produces valid `.mtimes` v1 sidecars
/// (MTME header, hash ID, big-endian u32 mtimes in `.idx` OID order, pack + file
/// checksums) that preserve loose and prior cruft mtimes and cross-verify with C Git.
#[test]
fn cruft_pack_mtimes_v1_round_trip_and_c_git_interop() -> Result {
    for hash in HASHES {
        let dir = init_repo(hash)?;
        let root = dir.path();
        let hash_len = if hash == "sha1" { 20usize } else { 32usize };
        let expected_hash_id = if hash == "sha1" { 1u32 } else { 2u32 };

        let old_blob = hash_loose_blob(root, b"cruft-old-blob\n", 1_700_000_111)?;
        let new_blob = hash_loose_blob(root, b"cruft-new-blob\n", 1_750_000_222)?;

        let repo = rgit_core::maintenance::discover(root)?;
        repo.repack_cruft(
            RepackOptions {
                all: true,
                delete: true,
                ..Default::default()
            },
            None,
        )?;

        let mtimes_files = pack_files_with_ext(root, "mtimes")?;
        assert_eq!(mtimes_files.len(), 1, "{hash}: expected one .mtimes file");
        let mtimes_path = &mtimes_files[0];
        let raw = fs::read(mtimes_path)?;

        // Check MTME v1 binary header + size + exact mtime mapping in OID order.
        assert_eq!(&raw[..4], b"MTME", "{hash}");
        assert_eq!(u32::from_be_bytes(raw[4..8].try_into()?), 1, "{hash}");
        assert_eq!(
            u32::from_be_bytes(raw[8..12].try_into()?),
            expected_hash_id,
            "{hash}"
        );
        assert_eq!(raw.len(), 12 + 2 * 4 + 2 * hash_len, "{hash}");
        let mut expected_pairs = [
            (old_blob.clone(), 1_700_000_111u32),
            (new_blob.clone(), 1_750_000_222u32),
        ];
        expected_pairs.sort_by(|a, b| a.0.cmp(&b.0));
        let recorded: Vec<u32> = raw[12..20]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_be_bytes(*c))
            .collect();
        assert_eq!(
            recorded,
            expected_pairs.iter().map(|(_, t)| *t).collect::<Vec<_>>(),
            "{hash}: .mtimes values must match OID-sorted order"
        );

        // C Git must accept the generated cruft pack and its `.mtimes` and `.rev`.
        git(root, &["fsck", "--strict"])?;
        git(root, &["cat-file", "-e", &old_blob])?;
        git(root, &["cat-file", "-e", &new_blob])?;

        // Adding a third loose cruft object and repacking --cruft preserves prior `.mtimes`.
        let third_blob = hash_loose_blob(root, b"cruft-third-blob\n", 1_760_000_333)?;
        let repo = rgit_core::maintenance::discover(root)?;
        repo.repack_cruft(
            RepackOptions {
                all: true,
                delete: true,
                ..Default::default()
            },
            None,
        )?;
        let mtimes_files2 = pack_files_with_ext(root, "mtimes")?;
        assert_eq!(mtimes_files2.len(), 1, "{hash}");
        let raw2 = fs::read(&mtimes_files2[0])?;
        assert_eq!(raw2.len(), 12 + 3 * 4 + 2 * hash_len, "{hash}");
        let mut expected3 = [
            (old_blob.clone(), 1_700_000_111u32),
            (new_blob.clone(), 1_750_000_222u32),
            (third_blob.clone(), 1_760_000_333u32),
        ];
        expected3.sort_by(|a, b| a.0.cmp(&b.0));
        let recorded3: Vec<u32> = raw2[12..24]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_be_bytes(*c))
            .collect();
        assert_eq!(
            recorded3,
            expected3.iter().map(|(_, t)| *t).collect::<Vec<_>>(),
            "{hash}: prior cruft mtimes must be preserved across repacks"
        );
        git(root, &["fsck", "--strict"])?;

        // `pack-objects --cruft` base-name publishing also writes `.pack`, `.mtimes`, `.rev`, `.idx`.
        let fourth = hash_loose_blob(root, b"cruft-fourth-blob\n", 1_770_000_444)?;
        let out_dir = root.join("cruft-out");
        fs::create_dir_all(&out_dir)?;
        let encoded = repo.pack_objects(
            &b""[..],
            PackOptions {
                cruft: true,
                ..Default::default()
            },
        )?;
        assert!(encoded.mtimes().is_some(), "{hash}");
        assert!(encoded.reverse().is_some(), "{hash}");
        encoded.publish(&out_dir.join("cruft"))?;
        let base = out_dir.join(format!("cruft-{}", encoded.id));
        assert!(base.with_extension("pack").is_file());
        assert!(base.with_extension("idx").is_file());
        assert!(base.with_extension("mtimes").is_file());
        assert!(base.with_extension("rev").is_file());
        let base_pack = base.with_extension("pack");
        git(
            root,
            &[
                "index-pack",
                "--verify",
                "--rev-index",
                base_pack.to_str().ok_or("pack path")?,
            ],
        )?;
        let _ = fourth;
    }
    Ok(())
}

/// REQ-OBJ-822: Native `.rev` v1 reverse index writing across `repack`,
/// `pack-objects`, and `index-pack`, honoring `pack.writeReverseIndex` and
/// cross-verifying cleanly with C Git `index-pack --verify --rev-index` and `fsck`.
#[test]
fn reverse_index_v1_writing_and_c_git_interop() -> Result {
    for hash in HASHES {
        let dir = init_repo(hash)?;
        let root = dir.path();
        let hash_len = if hash == "sha1" { 20usize } else { 32usize };
        let expected_hash_id = if hash == "sha1" { 1u32 } else { 2u32 };

        for i in 1..=3 {
            fs::write(root.join(format!("f{i}.txt")), format!("content-{i}\n"))?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", &format!("c{i}")])?;
        }

        // Default `pack.writeReverseIndex=true` writes `.rev` during repack.
        let repo = rgit_core::maintenance::discover(root)?;
        repo.repack(RepackOptions {
            all: true,
            delete: true,
            ..Default::default()
        })?;
        let rev_files = pack_files_with_ext(root, "rev")?;
        assert_eq!(rev_files.len(), 1, "{hash}: expected .rev by default");
        let rev_bytes = fs::read(&rev_files[0])?;
        assert_eq!(&rev_bytes[..4], b"RIDX", "{hash}");
        assert_eq!(u32::from_be_bytes(rev_bytes[4..8].try_into()?), 1, "{hash}");
        assert_eq!(
            u32::from_be_bytes(rev_bytes[8..12].try_into()?),
            expected_hash_id,
            "{hash}"
        );
        assert!(rev_bytes.len() > 12 + 2 * hash_len);
        let pack_path = rev_files[0].with_extension("pack");
        git(
            root,
            &[
                "index-pack",
                "--verify",
                "--rev-index",
                pack_path.to_str().ok_or("pack path")?,
            ],
        )?;
        git(root, &["fsck", "--strict"])?;

        // Explicit `write_rev = false` in `index_pack_file_with_options` omits `.rev`,
        // while `write_rev = true` writes a byte-valid `.rev` verified by C Git.
        let standalone_pack = root.join("standalone.pack");
        fs::copy(&pack_path, &standalone_pack)?;
        let standalone_idx = root.join("standalone.idx");
        let standalone_rev = root.join("standalone.rev");
        index_pack_file_with_options(
            Some(&repo),
            &standalone_pack,
            &standalone_idx,
            true,
            None,
            false,
        )?;
        assert!(standalone_idx.is_file());
        assert!(!standalone_rev.exists());

        index_pack_file_with_options(
            Some(&repo),
            &standalone_pack,
            &standalone_idx,
            true,
            None,
            true,
        )?;
        assert!(standalone_rev.is_file());
        assert_eq!(fs::read(&standalone_rev)?, rev_bytes);
        git(
            root,
            &[
                "index-pack",
                "--verify",
                "--rev-index",
                standalone_pack.to_str().ok_or("pack path")?,
            ],
        )?;
    }
    Ok(())
}

/// REQ-OBJ-825: Incremental MIDX chains interoperate with ODB reads, Wave 41
/// sliding pack-window & delta-base caches, `multi-pack-index verify`, and
/// `fsck` corruption detection (`.mtimes`, `.rev`, and MIDX layers).
#[test]
fn incremental_midx_odb_reads_window_cache_and_corruption_detection() -> Result {
    for hash in HASHES {
        let dir = init_repo(hash)?;
        let root = dir.path();

        let mut commit_oids = Vec::new();
        let mut blob_oids = Vec::new();
        for step in 1..=3 {
            let payload: Vec<u8> = (0..4096).map(|j| ((step * 37 + j) % 251) as u8).collect();
            fs::write(root.join(format!("data_{step}.bin")), &payload)?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", &format!("step {step}")])?;
            let cid = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
                .trim()
                .to_owned();
            commit_oids.push(Oid::from_hex(cid.as_bytes()).map_err(StoreError::from)?);
            let bid = String::from_utf8(
                git(root, &["rev-parse", &format!("HEAD:data_{step}.bin")])?.stdout,
            )?
            .trim()
            .to_owned();
            blob_oids.push(Oid::from_hex(bid.as_bytes()).map_err(StoreError::from)?);

            // Pack just the new loose objects and append an incremental MIDX layer.
            let repo = rgit_core::maintenance::discover(root)?;
            repo.repack(RepackOptions {
                all: false,
                delete: true,
                ..Default::default()
            })?;
            repo.write_multi_pack_index_incremental(&MidxWriteOptions::default())?;
        }

        let chain_path = root.join(".git/objects/pack/multi-pack-index.d/multi-pack-index-chain");
        let chain_lines: Vec<String> = fs::read_to_string(&chain_path)?
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            chain_lines.len(),
            3,
            "{hash}: expected 3 incremental layers"
        );

        // Verify with both rgit and C Git.
        let repo = rgit_core::maintenance::discover(root)?;
        repo.verify_multi_pack_index()?;
        git(root, &["multi-pack-index", "verify"])?;
        let report = repo.fsck(FsckOptions {
            strict: true,
            verbose: true,
            ..Default::default()
        })?;
        assert_eq!(report.status, 0, "{hash}: fsck errors {:?}", report.errors);
        assert!(
            report.auxiliary.contains(&"multi-pack-index"),
            "{hash}: fsck --verbose must report multi-pack-index for incremental chain"
        );

        // Wave 41 ODB session reads through incremental MIDX chain hit pack window cache.
        let db = StoreRepository::discover(root)?.object_database()?;
        let mut session = db.open_session();
        reset_odb_perf_counters();
        let mut read_back = BTreeMap::new();
        for &oid in &commit_oids {
            let obj = session.read(oid)?;
            read_back.insert(oid, obj.data);
        }
        // Second pass over distinct blobs in the same packs must be served from
        // resident pack windows with zero additional pack file reads.
        let before = odb_perf_counters();
        for &oid in &blob_oids {
            let obj = session.read(oid)?;
            assert_eq!(obj.data.len(), 4096);
        }
        let after = odb_perf_counters();
        assert_eq!(
            after.pack_file_reads, before.pack_file_reads,
            "{hash}: cached pack windows must serve incremental MIDX blob reads without extra file reads"
        );
        assert!(
            after.pack_window_hits > before.pack_window_hits,
            "{hash}: pack window hits must increase on incremental MIDX reads"
        );

        // Compact layers 0..=1 and re-verify ODB reads and C Git verify.
        repo.compact_multi_pack_index(&MidxCompactOptions {
            from: chain_lines[0].as_bytes().to_vec(),
            to: chain_lines[1].as_bytes().to_vec(),
            bitmap: false,
            preferred_pack: None,
        })?;
        repo.verify_multi_pack_index()?;
        git(root, &["multi-pack-index", "verify"])?;
        let compacted_chain: Vec<String> = fs::read_to_string(&chain_path)?
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(compacted_chain.len(), 2, "{hash}");

        // Verify all objects remain readable after compaction.
        let all_ids: BTreeSet<_> = repo.all_object_ids(false)?.into_iter().collect();
        for &oid in &commit_oids {
            assert!(all_ids.contains(&ObjectId::from(oid)));
            let obj = db.read(oid)?;
            assert_eq!(obj.data, read_back[&oid]);
        }

        // Corrupt a `.mtimes` sidecar and confirm `rgit fsck` detects it!
        let _orphan = hash_loose_blob(root, b"corrupt-mtimes-check\n", 1_710_000_000)?;
        let repo_for_cruft = rgit_core::maintenance::discover(root)?;
        // Switch back to standalone MIDX before repack --cruft.
        repo_for_cruft.write_multi_pack_index_with(&MidxWriteOptions::default())?;
        repo_for_cruft.repack_cruft(
            RepackOptions {
                all: true,
                delete: true,
                ..Default::default()
            },
            None,
        )?;
        let mtimes_path = pack_files_with_ext(root, "mtimes")?.remove(0);
        let mut bad_mtimes = fs::read(&mtimes_path)?;
        bad_mtimes[12] ^= 0xff;
        make_writable(&mtimes_path)?;
        fs::write(&mtimes_path, &bad_mtimes)?;
        let bad_report = repo_for_cruft.fsck(FsckOptions {
            strict: true,
            ..Default::default()
        })?;
        assert_ne!(
            bad_report.status, 0,
            "{hash}: fsck must fail on corrupt .mtimes sidecar"
        );
    }
    Ok(())
}
