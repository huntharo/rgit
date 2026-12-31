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
