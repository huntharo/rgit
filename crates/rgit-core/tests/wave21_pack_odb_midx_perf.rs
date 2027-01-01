use crate::common::{Result, git};
use rgit_core::{
    ObjectId, ObjectKind, Repository,
    plumbing::ObjectReader,
    store::{
        hotpath_counters,
        odb::{odb_perf_counters, reset_odb_perf_counters},
        reset_hotpath_counters,
    },
};
use std::{
    fs::{self, File},
    io::{Seek, SeekFrom, Write},
};

// A positional-read fixture, deliberately not an inventory. Populate only
// the selected record prefixes in a sparse file, with evenly spaced names
// so every interpolation estimate is exact. No pack digest is requested.
#[test]
fn configured_header_batches_bound_pack_and_index_bytes() -> Result {
    const ROWS: usize = 384 * 1024;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-q", "--object-format=sha1"])?;
    let stem = root
        .join(".git/objects/pack")
        .join(format!("pack-{}", "01".repeat(20)));
    let mut idx = Vec::with_capacity(ROWS * 28 + 1072);
    idx.extend_from_slice(b"\xfftOc\0\0\0\x02");
    for bucket in 1..=256 {
        idx.extend_from_slice(&((bucket * ROWS / 256) as u32).to_be_bytes());
    }
    for row in 0..ROWS {
        let prefix = (((row as u64) << 32) / ROWS as u64) as u32;
        idx.extend_from_slice(&prefix.to_be_bytes());
        idx.extend_from_slice(&[0; 16]);
    }
    let offsets = 1032 + ROWS * 24;
    idx.resize(offsets + ROWS * 4 + 40, 1);
    for (count, stride, expected) in [(100, 131072, 512), (1000, 131072, 512), (1024, 40960, 8192)]
    {
        let mut pack = File::create(stem.with_extension("pack"))?;
        pack.write_all(b"PACK\0\0\0\x02")?;
        pack.write_all(&(ROWS as u32).to_be_bytes())?;
        let mut ids = Vec::new();
        for n in 0..count {
            let row = n * ROWS / count;
            let pos = 12 + n * stride;
            let at = offsets + row * 4;
            idx[at..at + 4].copy_from_slice(&(pos as u32).to_be_bytes());
            pack.seek(SeekFrom::Start(pos as u64))?;
            pack.write_all(b"\x30\x78\x9c\x03\x00\x00\x00\x00\x01")?;
            let name = &idx[1032 + row * 20..][..20];
            let hex = name.iter().map(|b| format!("{b:02x}")).collect::<String>();
            ids.push(ObjectId::from_hex(hex.as_bytes())?);
        }
        pack.seek(SeekFrom::Start((count * stride) as u64))?;
        pack.write_all(&[1; 20])?;
        drop(pack);
        fs::write(stem.with_extension("idx"), &idx)?;
        let repo = Repository::discover(root)?;
        let mut reader = ObjectReader::new(&repo)?;
        reader.expect_long_walk();
        reset_odb_perf_counters();
        reset_hotpath_counters();
        let infos = reader.batch_info_exact(&ids)?;
        assert_eq!(infos.len(), count);
        assert!(infos.iter().all(|v| {
            v.as_ref()
                .is_some_and(|i| i.kind == ObjectKind::Blob && i.size == 0)
        }));
        let work = odb_perf_counters();
        assert_eq!(hotpath_counters().pack_headers, count);
        assert_eq!(
            work.direct_header_bytes + work.pack_window_bytes,
            count * expected,
            "{work:?}"
        );
        assert_eq!(work.point_resident_bytes, 0);
        let mut abbreviations = repo.abbreviations(Some(7))?;
        for &id in &ids[1..] {
            assert_eq!(abbreviations.diff_id(id)?, &id.to_string()[..7]);
        }
        assert!(
            (count * 1024..=count * 2100).contains(&work.point_index_bytes),
            "{work:?}"
        );
    }
    Ok(())
}

#[test]
fn sparse_ref_headers_do_not_shrink_payload_windows() -> Result {
    use rgit_core::ref_format::{Format, RefQuery, RefSource};

    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-q"])?;
    // Uncompressed, independent blobs keep the mean gap above 64 KiB.
    for i in 1..=16 {
        fs::write(root.join("blob"), vec![b'a' + i; 128 * 1024])?;
        let oid = git(root, &["hash-object", "-w", "blob"])?;
        let oid = std::str::from_utf8(&oid.stdout)?.trim();
        git(root, &["update-ref", &format!("refs/tags/b{i:02}"), oid])?;
    }
    git(
        root,
        &["-c", "pack.compression=0", "repack", "-adqf", "--window=0"],
    )?;
    let expected = git(root, &["for-each-ref", "--format=%(objectsize) %(raw)"])?;
    let repo = Repository::discover(root)?;
    reset_odb_perf_counters();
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
        count: None,
        format: &Format::parse("%(objectsize) %(raw)")?,
        config_directory: None,
        config_overrides: &[],
    })?;
    let work = odb_perf_counters();
    assert_eq!(rows.len(), 16);
    assert!(
        rows.join(&b'\n')
            == expected
                .stdout
                .strip_suffix(b"\n")
                .ok_or("missing newline")?
    );
    assert_eq!(work.direct_header_bytes, 16 * 512, "{work:?}");
    assert!((1..=16 * 5).contains(&work.pack_window_fills), "{work:?}");
    Ok(())
}

// One stored deflate block. Keep the large fixture cheap to construct, and
// let Git independently index every byte (including the Adler checksum).
fn stored(pack: &mut Vec<u8>, data: &[u8]) {
    let n = data.len() as u16;
    pack.extend([0x78, 1, 1]);
    pack.extend(n.to_le_bytes());
    pack.extend((!n).to_le_bytes());
    pack.extend_from_slice(data);
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in data {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    pack.extend(((b << 16) | a).to_be_bytes());
}

#[test]
fn header_chunks_resolve_cross_chunk_deltas_in_git_order() -> Result {
    use crate::common::git_command;
    use sha2::Digest;

    for format in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "--object-format", format])?;
        let digest = |bytes: &[u8]| -> Result<Vec<u8>> {
            Ok(if format == "sha1" {
                sha1dc::digest(bytes)
                    .map_err(|_| "fixture hash")?
                    .as_bytes()
                    .to_vec()
            } else {
                sha2::Sha256::digest(bytes).to_vec()
            })
        };
        const COUNT: u32 = 131_074;
        let mut pack = b"PACK\0\0\0\x02".to_vec();
        pack.extend(COUNT.to_be_bytes());
        for i in 0..COUNT - 3 {
            let mut data = [0; 128];
            data[..4].copy_from_slice(&i.to_be_bytes());
            pack.extend([0xb0, 8]);
            stored(&mut pack, &data);
        }
        // Final record of one chunk, then OFS and REF deltas in the next.
        pack.push(0x34);
        stored(&mut pack, b"base");
        pack.extend([0x67, 16]);
        stored(&mut pack, b"\x04\x04\x04next");
        pack.push(0x77);
        pack.extend(digest(b"blob 4\0next")?);
        stored(&mut pack, b"\x04\x04\x04last");
        pack.extend(digest(&pack)?);
        let input = root.join("input.pack");
        fs::write(&input, pack)?;
        let indexed = git_command(root)
            .args(["index-pack", "--stdin"])
            .stdin(File::open(input)?)
            .output()?;
        assert!(indexed.status.success(), "{indexed:?}");
        fs::write(root.join("other"), b"unpacked")?;
        git(root, &["hash-object", "-w", "other"])?;
        let repo = Repository::discover(root)?;
        for ordered in [true, false] {
            let mut args = vec!["cat-file", "--batch-check", "--batch-all-objects"];
            if !ordered {
                args.push("--unordered");
            }
            let expected = git(root, &args)?.stdout;
            let mut actual = Vec::with_capacity(expected.len());
            reset_hotpath_counters();
            reset_odb_perf_counters();
            assert!(repo.scan_object_headers(ordered, &mut |id, info, _| {
                writeln!(actual, "{id} {} {}", info.kind.as_str(), info.size)
            })?);
            assert!(actual == expected, "{format} ordered={ordered}");
            assert_eq!(hotpath_counters().pack_headers, COUNT as usize);
            assert_eq!(hotpath_counters().pack_record_reads, 0);
            if cfg!(unix) && std::thread::available_parallelism().is_ok_and(|n| n.get() > 1) {
                assert_eq!(odb_perf_counters().parallel_header_chunks, 33);
            }
        }
        let mut visits = 0;
        let failed = repo.scan_object_headers(false, &mut |_, _, _| {
            visits += 1;
            if visits == 3 {
                return Err(std::io::Error::other("stop"));
            }
            Ok(())
        });
        assert!(failed.is_err());
        assert_eq!(visits, 3);
    }
    Ok(())
}

#[test]
fn recursive_long_listing_reads_one_header_per_distinct_selected_blob() -> Result {
    use crate::common::git_command;
    use rgit_core::{BStr, TreeSelection};
    use std::process::Stdio;
    for unique in [100, 1000] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-q", "-b", "main"])?;
        let mut import = git_command(root)
            .args(["fast-import", "--quiet", "--depth=0"])
            .stdin(Stdio::piped())
            .spawn()?;
        let mut pipe = std::io::BufWriter::new(import.stdin.take().ok_or("fast-import")?);
        writeln!(
            pipe,
            "commit refs/heads/main\ncommitter A <a@a> 1700000000 +0000\ndata 1\nx"
        )?;
        for i in 0..unique {
            for copy in 0..42 {
                writeln!(
                    pipe,
                    "M 100644 inline drivers/gpu/d{copy:02}/f{i:04}\ndata 4\n{i:04}"
                )?;
            }
        }
        writeln!(pipe, "M 100644 inline other/cold\ndata 4\ncold\n\ndone")?;
        drop(pipe);
        assert!(import.wait()?.success());
        let repo = Repository::discover(root)?;
        reset_hotpath_counters();
        let rows = repo.list_tree(
            BStr::new("HEAD"),
            &TreeSelection {
                recursive: true,
                long: true,
                ..Default::default()
            },
            &[b"drivers/gpu".to_vec()],
        )?;
        assert_eq!(rows.len(), 42 * unique);
        assert!(rows.iter().all(|r| r.size == Some(4)));
        let work = hotpath_counters();
        assert_eq!(work.header_lookups, unique, "{work:?}");
        assert_eq!(work.pack_headers, unique, "{work:?}");
        assert_eq!(work.odb_blob_reads, 0);
        assert!(work.pack_catalog_opens <= 2, "{work:?}");
    }
    Ok(())
}
