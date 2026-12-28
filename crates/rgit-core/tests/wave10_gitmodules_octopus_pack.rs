//! A controlled REF_DELTA chain followed by siblings wider than the cache.
//! C Git independently indexes the input and verifies the emitted pack.
use crate::common::{Result, git, git_command};
use rgit_core::{
    Repository,
    maintenance::pack_plumbing::{PackOptions, verify_local_pack},
    store::{self, HashKind},
};
use sha2::Digest;
use std::{fs, io, path::Path};
use zlib_rs::{Deflate, DeflateFlush, Status};

fn digest(hash: HashKind, bytes: &[u8]) -> Result<Vec<u8>> {
    Ok(match hash {
        HashKind::Sha1 => sha1dc::digest(bytes)
            .map_err(|_| "fixture digest")?
            .as_bytes()
            .to_vec(),
        HashKind::Sha256 => sha2::Sha256::digest(bytes).to_vec(),
    })
}

fn record(pack: &mut Vec<u8>, kind: u8, base: &[u8], data: &[u8]) -> Result {
    let mut n = data.len() >> 4;
    let mut byte = (kind << 4) | (data.len() as u8 & 15);
    while n != 0 {
        pack.push(byte | 128);
        byte = n as u8 & 127;
        n >>= 7;
    }
    pack.push(byte);
    pack.extend(base);
    let mut stream = Deflate::new(1, true, 15);
    let mut buf = vec![0; data.len() + 1024];
    let status = stream
        .compress(data, &mut buf, DeflateFlush::Finish)
        .map_err(|e| io::Error::other(e.as_str()))?;
    assert_eq!(status, Status::StreamEnd);
    pack.extend(&buf[..stream.total_out() as usize]);
    Ok(())
}

fn fixture(root: &Path, hash: HashKind, count: u32) -> Result {
    let format = match hash {
        HashKind::Sha1 => "sha1",
        HashKind::Sha256 => "sha256",
    };
    git(root, &["init", "-b", "main", "--object-format", format])?;
    let mut pack = b"PACK\0\0\0\x02".to_vec();
    pack.extend((count + 2).to_be_bytes());
    let mut tree = Vec::new();
    let mut base = Vec::new();
    // Only the first four bytes vary. The remaining 131068 bytes are
    // copied in two instructions, ending with the implicit 64 KiB size.
    let mut blob = vec![b'x'; 131072];
    for i in 0..count {
        blob[..4].copy_from_slice(&i.to_be_bytes());
        if i == 0 {
            record(&mut pack, 3, &[], &blob)?;
        } else {
            let mut delta = vec![128, 128, 8, 128, 128, 8, 4];
            delta.extend(i.to_be_bytes());
            delta.extend([0xb1, 4, 0xfc, 0xff, 0x84, 1]);
            record(&mut pack, 7, &base, &delta)?;
        }
        let id = digest(hash, &[&b"blob 131072\0"[..], &blob].concat())?;
        tree.extend(format!("100644 file{i:04}\0").as_bytes());
        tree.extend(&id);
        if i < 32 {
            base = id;
        }
    }
    record(&mut pack, 2, &[], &tree)?;
    let hex = |id: Vec<u8>| id.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let tree_id = hex(digest(
        hash,
        &[format!("tree {}\0", tree.len()).as_bytes(), &tree].concat(),
    )?);
    let commit = format!(
        "tree {tree_id}\nauthor Test <t@example.org> 1700000000 +0000\ncommitter Test <t@example.org> 1700000000 +0000\n\nroot\n"
    );
    record(&mut pack, 1, &[], commit.as_bytes())?;
    let tip = hex(digest(
        hash,
        format!("commit {}\0{commit}", commit.len()).as_bytes(),
    )?);
    pack.extend(digest(hash, &pack)?);
    let input = root.join("source.pack");
    fs::write(&input, pack)?;
    let indexed = git_command(root)
        .args(["index-pack", "--stdin"])
        .stdin(fs::File::open(input)?)
        .output()?;
    assert!(indexed.status.success(), "{indexed:?}");
    git(root, &["update-ref", "HEAD", &tip])?;
    Ok(())
}

#[test]
fn shared_delta_bases_survive_growing_fanout() -> Result {
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        for count in [42, 84, 168] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            fixture(root, hash, count)?;
            let idx = fs::read_dir(root.join(".git/objects/pack"))?
                .filter_map(|f| f.ok())
                .map(|f| f.path())
                .find(|p| p.extension().is_some_and(|s| s == "idx"))
                .ok_or("index")?;
            let total = count as usize + 2;
            store::reset_hotpath_counters();
            let checked = verify_local_pack(&idx, hash)?;
            let work = store::hotpath_counters();
            assert_eq!(work.pack_record_reads, total, "{work:?}");
            let rows = checked
                .records()
                .collect::<std::result::Result<Vec<_>, _>>()?;
            assert_eq!(rows[31].delta.map(|(_, d)| d), Some(31));
            assert_eq!(rows[count as usize - 1].delta.map(|(_, d)| d), Some(32));

            let repo = Repository::discover_history(root)?;
            store::reset_hotpath_counters();
            let result = repo.pack_objects(
                &b"HEAD\n"[..],
                PackOptions {
                    revisions: true,
                    ..Default::default()
                },
            )?;
            let work = store::hotpath_counters();
            assert_eq!(work.rev_list_blob_reads, count as usize);
            assert_eq!(work.rev_list_tree_reads, 1);
            // One authentication and one compressed copy per selected row.
            assert!(work.pack_record_reads <= total * 2 + 2, "{work:?}");
            result.publish(&root.join("out"))?;
            git(
                root,
                &["verify-pack", "-v", &format!("out-{}.idx", result.id)],
            )?;
            assert_eq!(
                u32::from_be_bytes(result.data[8..12].try_into()?) as usize,
                total
            );

            // Preserve the deep chain, adding a Git-authored single-pack
            // bitmap. Its membership replaces the walk, never verification.
            git(root, &["repack", "-adb"])?;
            let repo = Repository::discover_history(root)?;
            let pack = |no_bitmap| {
                repo.pack_objects(
                    &b"HEAD\n"[..],
                    PackOptions {
                        revisions: true,
                        no_bitmap,
                        ..Default::default()
                    },
                )
            };
            let walked = pack(true)?;
            store::reset_hotpath_counters();
            let indexed = pack(false)?;
            let bitmap = store::hotpath_counters();
            assert_eq!(bitmap.rev_list_blob_reads, 0, "{bitmap:?}");
            assert!(
                (total..=total * 2 + 4).contains(&bitmap.pack_record_reads),
                "{bitmap:?}"
            );
            assert_eq!(indexed.data, walked.data);
            eprintln!(
                "{hash:?} records={total} walk={} bitmap={}",
                work.pack_record_reads, bitmap.pack_record_reads
            );
        }
    }
    Ok(())
}
