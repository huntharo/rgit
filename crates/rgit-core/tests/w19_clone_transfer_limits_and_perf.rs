//! Wave 19 Lane 1 tests:
//! - PWR-1224: Streaming pack indexing & filtered clones beyond the legacy
//!   262,144-object and 4,000,000-edge caps.
//! - PWR-1225: Parallel pack indexing + fused quarantine validation + packed-refs
//!   private clone publication parity across SHA-1 and SHA-256.
//! - PWR-1235 part 1: O(refs) `--reference` clone completeness on bitmap-backed
//!   and single-pack alternates, while still catching incomplete alternates.

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use rgit_core::{
    maintenance::pack_plumbing::{index_pack_file_with_options, verify_local_pack},
    transport::{
        CloneOptions, CloneReference, Options, clone_with, reset_validation_counters,
        validation_counters,
    },
    write::RefFormat,
};
use rgit_kernel::oid::HashKind;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn git(root: &Path, args: &[&str]) -> TestResult<Output> {
    let output = Command::new("git")
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env("GIT_CONFIG_COUNT", "0")
        .env("GIT_AUTHOR_NAME", "W19 Test")
        .env("GIT_AUTHOR_EMAIL", "w19@example.invalid")
        .env("GIT_COMMITTER_NAME", "W19 Test")
        .env("GIT_COMMITTER_EMAIL", "w19@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .args(args)
        .output()?;
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn file_url(path: &Path) -> Vec<u8> {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut url = String::from("file://");
    if !raw.starts_with('/') {
        url.push('/');
    }
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.:".contains(&byte) {
            url.push(char::from(byte));
        } else {
            use std::fmt::Write;
            let _ = write!(url, "%{byte:02X}");
        }
    }
    url.into_bytes()
}

/// PWR-1224: A packfile exceeding the legacy 262,144-object cap must stream,
/// index, and verify cleanly via the streaming `index_received` + `LocalPack`
/// path without hitting `pack object count` limits.
#[test]
fn large_pack_over_262k_objects_streams_and_indexes() -> TestResult {
    const COUNT: u32 = 270_000;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main", "--object-format=sha1"])?;
    let mut bytes = Vec::with_capacity(12 + (COUNT as usize) * 16 + 20);
    bytes.extend_from_slice(b"PACK\0\0\0\x02");
    bytes.extend_from_slice(&COUNT.to_be_bytes());
    for n in 0..COUNT {
        let data = n.to_be_bytes();
        // Type blob, 4 bytes, zlib header + one stored DEFLATE block.
        bytes.extend_from_slice(&[0x34, 0x78, 1, 1, 4, 0, 0xfb, 0xff]);
        bytes.extend_from_slice(&data);
        let mut a = 1u32;
        let mut b = 0u32;
        for byte in data {
            a += u32::from(byte);
            b += a;
        }
        bytes.extend_from_slice(&((b << 16) | a).to_be_bytes());
    }
    let digest = sha1dc::digest(&bytes).map_err(|_| "sha1 digest")?;
    bytes.extend_from_slice(digest.as_bytes());

    let pack_path = root.join("large-270k.pack");
    fs::write(&pack_path, &bytes)?;

    // Streaming `index-pack` (backed by parallel `index_received`) must succeed.
    let idx_path = root.join("large-270k.idx");
    let outcome = index_pack_file_with_options(None, &pack_path, &idx_path, false, None, false)?;
    assert_eq!(outcome.as_bytes(), digest.as_bytes());

    // `verify_local_pack` must also verify every record in the 270k pack.
    let verified = verify_local_pack(&pack_path, HashKind::Sha1)?;
    let mut seen = 0u32;
    for rec in verified.records() {
        let rec = rec?;
        assert_eq!(rec.size, 4);
        seen += 1;
    }
    assert_eq!(seen, COUNT);
    Ok(())
}

/// PWR-1224: Streaming filtered clones (`--filter=tree:0` and
/// `--filter=blob:none`) over `file://` succeed for both SHA-1 and SHA-256
/// and produce valid partial clones matching C Git history.
#[test]
fn filtered_clone_tree0_and_blob_none_stream_for_sha1_and_sha256() -> TestResult {
    for (fmt, _) in [("sha1", HashKind::Sha1), ("sha256", HashKind::Sha256)] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let src = root.join("src");
        fs::create_dir_all(&src)?;
        git(&src, &["init", "-qb", "main", "--object-format", fmt])?;
        for i in 0..8 {
            fs::create_dir_all(src.join("dir"))?;
            fs::write(src.join(format!("dir/f{i}.txt")), format!("payload {i}\n"))?;
            git(&src, &["add", "."])?;
            git(&src, &["commit", "-qm", &format!("c{i}")])?;
        }
        git(&src, &["repack", "-adq"])?;

        let url = file_url(&src);
        for (label, filter) in [
            ("tree0", b"tree:0".as_slice()),
            ("blob_none", b"blob:none".as_slice()),
        ] {
            let dst = root.join(format!("dst-{fmt}-{label}"));
            let opts = Options::default();
            let repo = clone_with(
                &url,
                &dst,
                CloneOptions {
                    bare: false,
                    checkout: false,
                    no_hardlinks: false,
                    depth: None,
                    cut: Default::default(),
                    single_branch: false,
                    branch: None,
                    filter: Some(filter),
                    bundle_uri: None,
                    ref_format: RefFormat::Files,
                    references: &[],
                    dissociate: false,
                },
                &opts,
            )?;
            drop(repo);
            assert_eq!(
                git(&dst, &["rev-parse", "HEAD"])?.stdout,
                git(&src, &["rev-parse", "HEAD"])?.stdout,
                "{fmt}/{label}"
            );
            assert_eq!(
                String::from_utf8(git(&dst, &["rev-list", "--count", "HEAD"])?.stdout)?.trim(),
                "8",
                "{fmt}/{label}"
            );
        }
    }
    Ok(())
}

/// PWR-1235 part 1: `--reference` clone against a bitmap-backed or single-pack
/// alternate performs O(refs) completeness verification (zero full-history
/// object inflation) while STILL catching an incomplete alternate missing a
/// loose blob and repairing it from the source.
#[test]
fn reference_clone_uses_o_refs_work_and_still_catches_incomplete_alternate() -> TestResult {
    for (fmt, _) in [("sha1", HashKind::Sha1), ("sha256", HashKind::Sha256)] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let src = root.join("src");
        fs::create_dir_all(&src)?;
        git(&src, &["init", "-qb", "main", "--object-format", fmt])?;
        for i in 0..32 {
            fs::write(
                src.join(format!("f{}.txt", i % 8)),
                format!("content {i}\n"),
            )?;
            git(&src, &["add", "."])?;
            git(&src, &["commit", "-qm", &format!("c{i}")])?;
            if i % 8 == 0 {
                git(&src, &["tag", &format!("v{i}")])?;
            }
        }

        // 1. Single-pack alternate WITHOUT bitmap: zero existing_reads via LocalPack closure check.
        git(&src, &["repack", "-adq"])?;
        let opts = Options::default();
        let dst_nobitmap = root.join(format!("dst-nobitmap-{fmt}"));
        reset_validation_counters();
        let repo = clone_with(
            src.as_os_str().as_encoded_bytes(),
            &dst_nobitmap,
            CloneOptions {
                bare: false,
                checkout: false,
                no_hardlinks: false,
                depth: None,
                cut: Default::default(),
                single_branch: false,
                branch: None,
                filter: None,
                bundle_uri: None,
                ref_format: RefFormat::Files,
                references: &[CloneReference {
                    path: &src,
                    required: true,
                }],
                dissociate: false,
            },
            &opts,
        )?;
        drop(repo);
        let counters = validation_counters();
        assert_eq!(counters.existing_reads, 0, "{fmt} single-pack no-bitmap");
        assert_eq!(
            counters.existing_blob_checks, 0,
            "{fmt} single-pack no-bitmap"
        );
        assert_eq!(
            fs::read_dir(dst_nobitmap.join(".git/objects/pack"))?.count(),
            0
        );
        git(&dst_nobitmap, &["fsck", "--strict"])?;
        assert!(dst_nobitmap.join(".git/packed-refs").is_file());

        // 2. Bitmap-backed alternate (`repack -adb`): O(refs) completeness check.
        git(&src, &["repack", "-adbq"])?;
        let dst_bitmap = root.join(format!("dst-bitmap-{fmt}"));
        reset_validation_counters();
        let repo = clone_with(
            src.as_os_str().as_encoded_bytes(),
            &dst_bitmap,
            CloneOptions {
                bare: false,
                checkout: false,
                no_hardlinks: false,
                depth: None,
                cut: Default::default(),
                single_branch: false,
                branch: None,
                filter: None,
                bundle_uri: None,
                ref_format: RefFormat::Files,
                references: &[CloneReference {
                    path: &src,
                    required: true,
                }],
                dissociate: false,
            },
            &opts,
        )?;
        drop(repo);
        let counters = validation_counters();
        assert_eq!(counters.existing_reads, 0, "{fmt} bitmap");
        assert_eq!(counters.existing_blob_checks, 0, "{fmt} bitmap");
        assert_eq!(
            fs::read_dir(dst_bitmap.join(".git/objects/pack"))?.count(),
            0
        );
        git(&dst_bitmap, &["fsck", "--strict"])?;

        // 3. Incomplete alternate (missing loose blob): MUST detect & transfer from src!
        fs::write(src.join("f0.txt"), "latest loose change\n")?;
        git(&src, &["commit", "-qam", "loose tip"])?;
        let blob_oid = String::from_utf8(git(&src, &["rev-parse", "HEAD:f0.txt"])?.stdout)?;
        let blob_oid = blob_oid.trim();
        let loose_rel = Path::new(".git/objects")
            .join(&blob_oid[..2])
            .join(&blob_oid[2..]);
        let partial = root.join(format!("partial-{fmt}"));
        git(
            root,
            &[
                "clone",
                "-q",
                "--no-hardlinks",
                "--no-checkout",
                src.to_str().ok_or("src path")?,
                partial.to_str().ok_or("partial path")?,
            ],
        )?;
        fs::remove_file(partial.join(&loose_rel))?;

        let filled = root.join(format!("filled-{fmt}"));
        let repo = clone_with(
            src.as_os_str().as_encoded_bytes(),
            &filled,
            CloneOptions {
                bare: false,
                checkout: false,
                no_hardlinks: false,
                depth: None,
                cut: Default::default(),
                single_branch: false,
                branch: None,
                filter: None,
                bundle_uri: None,
                ref_format: RefFormat::Files,
                references: &[CloneReference {
                    path: &partial,
                    required: true,
                }],
                dissociate: false,
            },
            &opts,
        )?;
        drop(repo);
        git(&filled, &["fsck", "--strict"])?;
        fs::remove_file(filled.join(".git/objects/info/alternates"))?;
        assert_eq!(
            git(&filled, &["cat-file", "blob", blob_oid])?.stdout,
            b"latest loose change\n"
        );
    }
    Ok(())
}
