//! Wave 15 Lane 4 (`PWR-1163` / `PWR-1168`):
//! - `W15-P3`: `multi-pack-index write --bitmap` `n/2n/4n` scaling across
//!   growing pack counts, sound idempotent reuse, staleness/corruption
//!   invalidation, and SHA-1 + SHA-256 C Git interop.
//! - `W15-P8` (`p5315`): `pack-objects --revs --filter=blob:none` sparse-range
//!   `n/2n/4n` scaling (flat with unrelated store size, zero blob reads, one
//!   checksum for small non-positional packs) and exact SHA-1 + SHA-256 C Git parity.

use crate::common::{Result, git, git_command};
use rgit_core::{
    Repository,
    maintenance::pack_plumbing::{MidxWriteOptions, PackOptions},
    rev_list::ObjectFilter,
    store,
};
use std::{collections::BTreeSet, fs, io::Write, path::Path, process::Stdio};

fn verify_pack_oids_against_git(
    root: &Path,
    rgit_pack: &[u8],
    stdin_revs: &str,
    filtered: bool,
) -> Result<usize> {
    let tmp = tempfile::tempdir()?;
    let rgit_pack_path = tmp.path().join("rgit.pack");
    let rgit_idx_path = tmp.path().join("rgit.idx");
    let git_pack_path = tmp.path().join("git.pack");
    let git_idx_path = tmp.path().join("git.idx");

    fs::write(&rgit_pack_path, rgit_pack)?;

    let mut git_pack_args = vec!["pack-objects", "--stdout", "--revs", "-q"];
    if filtered {
        git_pack_args.push("--filter=blob:none");
    }
    let mut child = git_command(root)
        .args(&git_pack_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_revs.as_bytes())?;
    }
    let git_out = child.wait_with_output()?;
    assert!(
        git_out.status.success(),
        "git {git_pack_args:?} failed: {}",
        String::from_utf8_lossy(&git_out.stderr)
    );
    fs::write(&git_pack_path, &git_out.stdout)?;

    let mut rgit_index_args = vec!["index-pack"];
    if !filtered {
        rgit_index_args.push("--strict");
    }
    rgit_index_args.push("-o");
    rgit_index_args.push(rgit_idx_path.to_str().ok_or("non-utf8 idx path")?);
    rgit_index_args.push(rgit_pack_path.to_str().ok_or("non-utf8 pack path")?);
    git(root, &rgit_index_args)?;

    git(
        root,
        &[
            "index-pack",
            "-o",
            git_idx_path.to_str().ok_or("non-utf8 idx path")?,
            git_pack_path.to_str().ok_or("non-utf8 pack path")?,
        ],
    )?;

    let parse_oids = |idx: &Path| -> Result<BTreeSet<String>> {
        let out = git(root, &["verify-pack", "-v", idx.to_str().ok_or("idx")?])?;
        let text = String::from_utf8(out.stdout)?;
        Ok(text
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .filter(|id| id.len() >= 40 && id.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(str::to_owned)
            .collect())
    };
    let actual = parse_oids(&rgit_idx_path)?;
    let expected = parse_oids(&git_idx_path)?;
    assert_eq!(
        actual, expected,
        "OID mismatch for stdin={stdin_revs:?} filtered={filtered}"
    );
    assert_eq!(
        u32::from_be_bytes(rgit_pack[8..12].try_into()?) as usize,
        expected.len()
    );
    Ok(expected.len())
}

fn fast_import_pack(
    root: &Path,
    branch: &str,
    start_idx: usize,
    count: usize,
    from_ref: Option<&str>,
) -> Result {
    let mut input = String::new();
    for i in 0..count {
        let n = start_idx + i;
        input.push_str(&format!(
            "commit {branch}\ncommitter Wave15 <w15@example.invalid> {} +0000\ndata 8\ncmt-{n:04}\n",
            1_700_000_000 + n
        ));
        if i == 0
            && let Some(parent) = from_ref
        {
            input.push_str(&format!("from {parent}\n"));
        }
        let body = format!("payload for commit {n:04} in {branch}\n");
        input.push_str(&format!(
            "M 100644 inline dir{}/file{}.txt\ndata {}\n{body}",
            n % 4,
            n % 12,
            body.len()
        ));
    }
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    assert!(
        out.status.success(),
        "fast-import failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    git(root, &["repack", "-dq"])?;
    Ok(())
}

#[test]
fn w15_p3_midx_write_bitmap_scaling_and_idempotent_reuse() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut fresh_record_reads = Vec::new();
        for n_packs in [4usize, 8, 16] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
            git(root, &["config", "gc.auto", "0"])?;
            git(root, &["config", "maintenance.auto", "false"])?;

            let commits_per_pack = 12;
            for p in 0..n_packs {
                let from = (p > 0).then_some("refs/heads/main^0");
                fast_import_pack(
                    root,
                    "refs/heads/main",
                    p * commits_per_pack,
                    commits_per_pack,
                    from,
                )?;
            }

            let repo = Repository::discover_history(root)?;
            store::reset_hotpath_counters();
            let wrote = repo.write_multi_pack_index_with(&MidxWriteOptions {
                bitmap: true,
                ..Default::default()
            })?;
            assert!(wrote, "{hash}/{n_packs}: expected bitmap written");
            let fresh_work = store::hotpath_counters();
            assert_eq!(
                fresh_work.pack_verifies, n_packs,
                "{hash}/{n_packs}: expected 1 pack verify per pack, got {fresh_work:?}"
            );
            fresh_record_reads.push(fresh_work.pack_record_reads);

            // C Git MIDX & bitmap verification.
            git(root, &["multi-pack-index", "verify"])?;
            git(root, &["rev-list", "--test-bitmap", "HEAD"])?;
            let count_plain = String::from_utf8(
                git(root, &["rev-list", "--count", "--objects", "--all"])?.stdout,
            )?;
            let count_bitmap = String::from_utf8(
                git(
                    root,
                    &[
                        "rev-list",
                        "--use-bitmap-index",
                        "--count",
                        "--objects",
                        "--all",
                    ],
                )?
                .stdout,
            )?;
            assert_eq!(count_plain, count_bitmap, "{hash}/{n_packs}");

            // Sound idempotent re-run: verify checksums without inflating records.
            store::reset_hotpath_counters();
            let reused = repo.write_multi_pack_index_with(&MidxWriteOptions {
                bitmap: true,
                ..Default::default()
            })?;
            assert!(
                reused,
                "{hash}/{n_packs}: idempotent run should report bitmap"
            );
            let reuse_work = store::hotpath_counters();
            assert_eq!(
                reuse_work.pack_verifies, n_packs,
                "{hash}/{n_packs}: reuse checks each pack checksum: {reuse_work:?}"
            );
            assert_eq!(
                reuse_work.pack_record_reads, 0,
                "{hash}/{n_packs}: idempotent reuse should not inflate records: {reuse_work:?}"
            );
            git(root, &["multi-pack-index", "verify"])?;
            git(root, &["rev-list", "--test-bitmap", "HEAD"])?;

            // Staleness & corruption invalidation checks on the 4-pack fixture.
            if n_packs == 4 {
                // 1. Adding a new pack invalidates reuse and rebuilds cleanly.
                fast_import_pack(
                    root,
                    "refs/heads/main",
                    n_packs * commits_per_pack,
                    commits_per_pack,
                    Some("refs/heads/main^0"),
                )?;
                store::reset_hotpath_counters();
                assert!(repo.write_multi_pack_index_with(&MidxWriteOptions {
                    bitmap: true,
                    ..Default::default()
                })?);
                let after_add = store::hotpath_counters();
                assert_eq!(
                    after_add.pack_verifies,
                    n_packs + 1,
                    "{hash}: {after_add:?}"
                );
                git(root, &["multi-pack-index", "verify"])?;
                git(root, &["rev-list", "--test-bitmap", "HEAD"])?;

                // 2. Requesting a different --preferred-pack forces rebuild.
                let pack_dir = root.join(".git/objects/pack");
                let mut idxs: Vec<String> = fs::read_dir(&pack_dir)?
                    .filter_map(|e| e.ok())
                    .filter_map(|e| {
                        let name = e.file_name().to_string_lossy().into_owned();
                        name.ends_with(".idx").then_some(name)
                    })
                    .collect();
                idxs.sort();
                let preferred = |raw: &[u8]| -> Result<String> {
                    let mut table = raw[12..].as_chunks::<12>().0.iter().take(raw[6] as usize);
                    let row = table.find(|r| &r[..4] == b"BTMP").ok_or("missing BTMP")?;
                    let start = u64::from_be_bytes(row[4..].try_into()?) as usize;
                    let i = raw[start..]
                        .as_chunks::<8>()
                        .0
                        .iter()
                        .take(idxs.len())
                        .position(|r| r[..4] == [0; 4] && r[4..] != [0; 4])
                        .ok_or("missing preferred range")?;
                    Ok(idxs[i].clone())
                };
                let midx = pack_dir.join("multi-pack-index");
                let default_name = preferred(&fs::read(&midx)?)?;
                let alt_preferred = idxs
                    .iter()
                    .find(|name| **name != default_name)
                    .ok_or("missing idx")?
                    .clone();
                store::reset_hotpath_counters();
                assert!(repo.write_multi_pack_index_with(&MidxWriteOptions {
                    bitmap: true,
                    preferred_pack: Some(alt_preferred.as_bytes().to_vec()),
                })?);
                assert_eq!(preferred(&fs::read(&midx)?)?, alt_preferred);
                // Re-running with the same preferred pack hits the idempotent path.
                store::reset_hotpath_counters();
                assert!(repo.write_multi_pack_index_with(&MidxWriteOptions {
                    bitmap: true,
                    preferred_pack: Some(alt_preferred.as_bytes().to_vec()),
                })?);
                assert_eq!(store::hotpath_counters().pack_record_reads, 0, "{hash}");
                repo.write_multi_pack_index_with(&MidxWriteOptions {
                    bitmap: true,
                    ..Default::default()
                })?;
                assert_eq!(preferred(&fs::read(&midx)?)?, default_name);
                repo.write_multi_pack_index_with(&MidxWriteOptions::default())?;
                assert_eq!(fs::read(&midx)?[4], 2);
                repo.write_multi_pack_index_with(&MidxWriteOptions {
                    bitmap: true,
                    ..Default::default()
                })?;
                git(root, &["multi-pack-index", "verify"])?;
                git(root, &["rev-list", "--test-bitmap", "HEAD"])?;

                // 3. Moving a ref to an already-packed but previously-unreached commit
                //    invalidates bitmap freshness and triggers rebuild.
                fast_import_pack(root, "refs/heads/side", 900, 3, None)?;
                let side_tip =
                    String::from_utf8(git(root, &["rev-parse", "refs/heads/side"])?.stdout)?
                        .trim()
                        .to_owned();
                git(root, &["branch", "-D", "side"])?;
                assert!(repo.write_multi_pack_index_with(&MidxWriteOptions {
                    bitmap: true,
                    ..Default::default()
                })?);
                // Restore ref pointing to already-packed commit outside prior bitmap reachability.
                git(root, &["update-ref", "refs/heads/side", &side_tip])?;
                store::reset_hotpath_counters();
                assert!(repo.write_multi_pack_index_with(&MidxWriteOptions {
                    bitmap: true,
                    ..Default::default()
                })?);
                let after_ref_move = store::hotpath_counters();
                assert!(
                    after_ref_move.pack_verifies >= n_packs + 2,
                    "{hash}: new ref root must invalidate cached bitmap: {after_ref_move:?}"
                );
                git(root, &["rev-list", "--test-bitmap", "refs/heads/side"])?;

                // 4. Corrupting the .bitmap file invalidates reuse and rebuilds cleanly.
                let raw = fs::read(&midx)?;
                let width = if hash == "sha1" { 20 } else { 32 };
                let hex: String = raw[raw.len() - width..]
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                let bitmap_path = pack_dir.join(format!("multi-pack-index-{hex}.bitmap"));
                let mut bm_bytes = fs::read(&bitmap_path)?;
                let last = bm_bytes.len() - 1;
                bm_bytes[last] ^= 0xFF;
                fs::write(&bitmap_path, &bm_bytes)?;
                store::reset_hotpath_counters();
                assert!(repo.write_multi_pack_index_with(&MidxWriteOptions {
                    bitmap: true,
                    ..Default::default()
                })?);
                assert!(
                    store::hotpath_counters().pack_verifies >= n_packs + 2,
                    "{hash}: corrupt bitmap must trigger rebuild"
                );
                git(root, &["multi-pack-index", "verify"])?;
                git(root, &["rev-list", "--test-bitmap", "HEAD"])?;

                // 5. Corrupting a pack trailer fails closed (must never reuse).
                let pack_path = fs::read_dir(&pack_dir)?
                    .filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .find(|p| p.extension().is_some_and(|ext| ext == "pack"))
                    .ok_or("missing pack file")?;
                let mut pack_bytes = fs::read(&pack_path)?;
                let plen = pack_bytes.len();
                let idx = pack_path.with_extension("idx");
                let bytes = fs::read(&idx)?;
                fs::remove_file(&idx)?;
                fs::write(&idx, &bytes[..8])?;
                assert!(
                    repo.write_multi_pack_index_with(&MidxWriteOptions {
                        bitmap: true,
                        ..Default::default()
                    })
                    .is_err()
                );
                fs::write(idx, bytes)?;
                pack_bytes[14] ^= 1;
                fs::remove_file(&pack_path)?;
                fs::write(&pack_path, &pack_bytes)?;
                assert!(
                    repo.write_multi_pack_index_with(&MidxWriteOptions {
                        bitmap: true,
                        ..Default::default()
                    })
                    .is_err()
                );
                pack_bytes[14] ^= 1;
                pack_bytes[plen - 1] ^= 0x01;
                fs::remove_file(&pack_path)?;
                fs::write(&pack_path, &pack_bytes)?;
                assert!(
                    repo.write_multi_pack_index_with(&MidxWriteOptions {
                        bitmap: true,
                        ..Default::default()
                    })
                    .is_err(),
                    "{hash}: corrupt pack trailer must fail closed"
                );
            }
        }

        // Subquadratic (strictly linear) scaling across 4 / 8 / 16 packs.
        assert!(
            fresh_record_reads[1] <= fresh_record_reads[0] * 2 + 64,
            "{hash}: 4->8 pack scaling superlinear: {fresh_record_reads:?}"
        );
        assert!(
            fresh_record_reads[2] <= fresh_record_reads[0] * 4 + 128,
            "{hash}: 4->16 pack scaling superlinear: {fresh_record_reads:?}"
        );
    }
    Ok(())
}

#[test]
fn w15_p8_pack_objects_sparse_range_blob_none_scaling_and_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut range_record_reads = Vec::new();
        for base_commits in [30usize, 60, 120] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
            git(root, &["config", "gc.auto", "0"])?;
            git(root, &["config", "maintenance.auto", "false"])?;

            // Build `base_commits` of unrelated packed history on `refs/heads/archive`
            // (growing store & blob count 1x / 2x / 4x inside the same packfile),
            // plus a fixed `main` history with a merge commit and 8-commit tip range.
            let mut input = String::new();
            for i in 0..base_commits {
                input.push_str(&format!(
                    "commit refs/heads/archive\ncommitter Arch <a@example.invalid> {} +0000\ndata 9\narch-{i:04}\n",
                    1_690_000_000 + i * 10
                ));
                for f in 0..4 {
                    let body = format!("archive blob {i:04}-{f} {}", "x".repeat(64));
                    input.push_str(&format!(
                        "M 100644 inline arch{}/sub{}/f{}.txt\ndata {}\n{body}",
                        (i + f) % 6,
                        f % 2,
                        (i * 3 + f) % 24,
                        body.len()
                    ));
                }
            }
            for i in 0..10usize {
                input.push_str(&format!(
                    "commit refs/heads/main\nmark :{}\ncommitter Base <b@example.invalid> {} +0000\ndata 9\nbase-{i:04}\n",
                    i + 1,
                    1_700_000_000 + i * 10
                ));
                for f in 0..4 {
                    let body = format!("base blob {i:04}-{f} {}", "y".repeat(64));
                    input.push_str(&format!(
                        "M 100644 inline pkg{}/sub{}/f{}.txt\ndata {}\n{body}",
                        (i + f) % 4,
                        f % 2,
                        (i * 3 + f) % 16,
                        body.len()
                    ));
                }
            }
            let base_mark = 10usize;
            let side_mark = 11usize;
            // Side branch off base tip, then merge + linear tip commits.
            input.push_str(&format!(
                "commit refs/heads/side\nmark :{side_mark}\ncommitter Side <s@example.invalid> {} +0000\ndata 5\nside\nfrom :{base_mark}\n",
                1_700_500_000
            ));
            let sbody = "side branch file\n";
            input.push_str(&format!(
                "M 100644 inline pkg0/side.txt\ndata {}\n{sbody}",
                sbody.len()
            ));
            input.push_str(&format!(
                "commit refs/heads/main\ncommitter Tip <t@example.invalid> {} +0000\ndata 6\nmerge\nfrom :{base_mark}\nmerge :{side_mark}\n",
                1_700_500_010
            ));
            for t in 0..7usize {
                input.push_str(&format!(
                    "commit refs/heads/main\ncommitter Tip <t@example.invalid> {} +0000\ndata 8\ntip-{t:04}\n",
                    1_700_500_020 + t * 10
                ));
                let body = format!("tip modification {t:04}\n");
                input.push_str(&format!(
                    "M 100644 inline pkg0/sub0/tip{t}.txt\ndata {}\n{body}",
                    body.len()
                ));
            }
            let mut child = git_command(root)
                .args(["fast-import", "--quiet"])
                .stdin(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(input.as_bytes())?;
            }
            let out = child.wait_with_output()?;
            assert!(
                out.status.success(),
                "fast-import failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            git(root, &["repack", "-adq"])?;
            git(root, &["commit-graph", "write", "--reachable"])?;

            let repo = Repository::discover_history(root)?;
            let range_input = "HEAD\n^HEAD~8\n";

            // 1. `--revs --filter=blob:none` with negative range.
            store::reset_hotpath_counters();
            let mut filtered_pack = Vec::new();
            repo.pack_objects_to(
                range_input.as_bytes(),
                PackOptions {
                    revisions: true,
                    filter: Some(ObjectFilter::BlobNone),
                    delta_base_offset: true,
                    ..Default::default()
                },
                false,
                None,
                &mut filtered_pack,
            )?;
            let work = store::hotpath_counters();
            let idx_len = fs::read_dir(root.join(".git/objects/pack"))?
                .filter_map(std::result::Result::ok)
                .find(|entry| entry.path().extension().is_some_and(|ext| ext == "idx"))
                .ok_or("missing pack index")?
                .metadata()?
                .len();
            let expected_verifies = usize::from(idx_len < 64 * 1024);
            assert_eq!(
                work.pack_verifies, expected_verifies,
                "{hash}/{base_commits}: idx_len={idx_len} expected pack_verifies={expected_verifies}: {work:?}"
            );
            assert_eq!(
                work.odb_blob_reads, 0,
                "{hash}/{base_commits}: blob:none must not inflate blobs: {work:?}"
            );
            range_record_reads.push(work.pack_record_reads);
            let count = verify_pack_oids_against_git(root, &filtered_pack, range_input, true)?;
            assert!(
                count >= 15,
                "{hash}/{base_commits}: unexpected small count {count}"
            );

            // 2. Unfiltered `--revs` with negative range (both OFS_DELTA on & off).
            if base_commits == 30 {
                for delta_base_offset in [true, false] {
                    let mut full_pack = Vec::new();
                    repo.pack_objects_to(
                        range_input.as_bytes(),
                        PackOptions {
                            revisions: true,
                            delta_base_offset,
                            ..Default::default()
                        },
                        false,
                        None,
                        &mut full_pack,
                    )?;
                    verify_pack_oids_against_git(root, &full_pack, range_input, false)?;
                }

                // 3. Explicit annotated tag to a blob + negative range under `--filter=blob:none`.
                git(
                    root,
                    &[
                        "tag",
                        "-a",
                        "blob-tag",
                        "-m",
                        "tagged blob",
                        "HEAD:pkg0/sub0/tip0.txt",
                    ],
                )?;
                git(root, &["repack", "-adq"])?;
                let tag_range = "HEAD\nblob-tag\n^HEAD~8\n";
                let mut tag_pack = Vec::new();
                repo.pack_objects_to(
                    tag_range.as_bytes(),
                    PackOptions {
                        revisions: true,
                        filter: Some(ObjectFilter::BlobNone),
                        delta_base_offset: true,
                        ..Default::default()
                    },
                    false,
                    None,
                    &mut tag_pack,
                )?;
                verify_pack_oids_against_git(root, &tag_pack, tag_range, true)?;
            }
        }

        // Work for fixed `HEAD ^HEAD~8` must stay flat (O(range), not O(store))
        // as unrelated history grows 4x (`30 -> 60 -> 120` base commits).
        assert!(
            range_record_reads[2] <= range_record_reads[0] + 64,
            "{hash}: sparse range record reads grew with unrelated store size: {range_record_reads:?}"
        );
    }
    Ok(())
}
