use crate::common::{Result, git, git_command};
use rgit_core::{
    Repository,
    maintenance::pack_plumbing::{MidxWriteOptions, PackOptions},
    rev_list::ObjectFilter,
    store,
};
use std::{collections::BTreeSet, fs, path::Path};

fn verify_pack(root: &Path, bytes: &[u8], filtered: bool) -> Result {
    fs::write(root.join("result.pack"), bytes)?;
    // Filtered packs intentionally reference omitted blobs. Verify their
    // indices independently, and enforce full closure for unfiltered output.
    let mut args = vec!["index-pack"];
    if !filtered {
        args.push("--strict");
    }
    args.push("result.pack");
    git(root, &args)?;
    let rows = String::from_utf8(git(root, &["verify-pack", "-v", "result.idx"])?.stdout)?;
    let mut list = vec!["rev-list", "--objects", "--no-object-names", "--all"];
    if filtered {
        list.push("--filter=blob:none");
    }
    let oracle = String::from_utf8(git(root, &list)?.stdout)?;
    let expected: BTreeSet<_> = oracle.lines().collect();
    let actual: BTreeSet<_> = rows
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|id| id.len() >= 40 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .collect();
    assert_eq!(actual, expected);
    assert_eq!(
        u32::from_be_bytes(bytes[8..12].try_into()?) as usize,
        expected.len()
    );
    fs::remove_file(root.join("result.idx"))?;
    Ok(())
}

#[test]
fn midx_and_whole_pack_reuse_verify_each_record_once() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-b", "main", "--object-format", hash])?;
        for batch in 0..2 {
            let mut input = String::new();
            for i in 0..180 {
                let n = batch * 180 + i;
                input.push_str(&format!(
                    "commit refs/heads/main\ncommitter Test <t@example.com> {} +0000\ndata 2\nx\n",
                    1700000000 + n
                ));
                if batch != 0 && i == 0 {
                    input.push_str("from refs/heads/main^0\n");
                }
                let body = format!("shared contents modified {n}\n");
                input.push_str(&format!(
                    "M 100644 inline f{}\ndata {}\n{body}",
                    n % 16,
                    body.len()
                ));
            }
            fs::write(root.join("input"), input)?;
            let out = git_command(root)
                .args(["fast-import", "--quiet"])
                .stdin(fs::File::open(root.join("input"))?)
                .output()?;
            assert!(out.status.success(), "{out:?}");
            git(root, &["repack", "-dq"])?;
        }
        let repo = Repository::discover_history(root)?;
        store::reset_hotpath_counters();
        assert!(repo.write_multi_pack_index_with(&MidxWriteOptions {
            bitmap: true,
            ..Default::default()
        })?);
        let work = store::hotpath_counters();
        assert_eq!(work.pack_verifies, 2);
        assert!(work.pack_record_reads <= 1080 + 8, "{work:?}");
        git(root, &["multi-pack-index", "verify"])?;
        git(root, &["rev-list", "--test-bitmap", "HEAD"])?;
        for delta_base_offset in [true, false] {
            store::reset_hotpath_counters();
            let mut output = Vec::new();
            repo.pack_objects_to(
                std::io::empty(),
                PackOptions {
                    all: true,
                    revisions: true,
                    delta_base_offset,
                    ..Default::default()
                },
                false,
                None,
                &mut output,
            )?;
            let work = store::hotpath_counters();
            assert_eq!(work.pack_verifies, 2);
            assert!(work.pack_record_reads <= 1080 + 8, "{work:?}");
            verify_pack(root, &output, false)?;
        }
        let dir = root.join(".git/objects/pack");
        let path = fs::read_dir(dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|ext| ext == "pack"))
            .ok_or("pack")?;
        let mut bytes = fs::read(&path)?;
        bytes[13] ^= 1;
        fs::remove_file(&path)?;
        fs::write(path, bytes)?;
        let mut output = Vec::new();
        assert!(
            repo.pack_objects_to(
                std::io::empty(),
                PackOptions {
                    all: true,
                    revisions: true,
                    ..Default::default()
                },
                false,
                None,
                &mut output
            )
            .is_err()
        );
        assert!(output.is_empty());
    }
    Ok(())
}

#[test]
fn filtered_tree_edges_skip_blob_payloads_but_keep_explicit_targets() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-b", "main", "--object-format", hash])?;
        for n in [16, 32, 64] {
            for i in 0..n {
                fs::write(root.join(format!("file{i}")), format!("content {i}"))?;
            }
            git(root, &["add", "."])?;
            git(root, &["commit", "-m", "more files"])?;
            git(root, &["repack", "-adb"])?;
            let repo = Repository::discover_history(root)?;
            for no_bitmap in [false, true] {
                store::reset_hotpath_counters();
                let pack = repo.pack_objects(
                    std::io::empty(),
                    PackOptions {
                        all: true,
                        revisions: true,
                        filter: Some(ObjectFilter::BlobNone),
                        no_bitmap,
                        ..Default::default()
                    },
                )?;
                let work = store::hotpath_counters();
                assert_eq!(work.odb_blob_reads, 0, "{work:?}");
                assert!(work.pack_record_reads < 24, "{work:?}");
                verify_pack(root, &pack.data, true)?;
                fs::remove_file(root.join("result.pack"))?;
            }
        }
        git(root, &["tag", "-a", "blob", "-m", "explicit", "HEAD:file0"])?;
        git(root, &["repack", "-adb"])?;
        let repo = Repository::discover_history(root)?;
        let pack = repo.pack_objects(
            std::io::empty(),
            PackOptions {
                all: true,
                revisions: true,
                filter: Some(ObjectFilter::BlobNone),
                ..Default::default()
            },
        )?;
        verify_pack(root, &pack.data, true)?;
    }
    Ok(())
}
