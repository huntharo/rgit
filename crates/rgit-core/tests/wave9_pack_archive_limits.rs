//! Deterministic work and corruption oracles for trusted local plumbing.
use crate::common::{Result, git};
use rgit_core::{
    BStr, Repository,
    archive::{ArchiveFormat, ArchiveOptions},
    maintenance::pack_plumbing::{PackOptions, verify_local_pack},
    store::{self, HashKind},
};
use std::{
    fs,
    io::{self, Write},
};

#[test]
fn increasing_shared_history_expands_each_object_once() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main"])?;
    fs::create_dir(root.join("sub"))?;
    fs::write(root.join("sub/file"), "shared\n")?;
    git(root, &["add", "sub"])?;
    let mut previous = 0;
    for n in [4, 8, 16] {
        for _ in previous..n {
            git(root, &["commit", "--allow-empty", "-m", "same tree"])?;
        }
        previous = n;
        git(root, &["repack", "-ad"])?;
        let tips = git(root, &["rev-list", "HEAD"])?.stdout;
        let repo = Repository::discover_history(root)?;
        store::reset_hotpath_counters();
        let pack = repo.pack_objects(
            &[tips.as_slice(), tips.as_slice()].concat()[..],
            PackOptions {
                revisions: true,
                no_bitmap: true,
                ..Default::default()
            },
        )?;
        let work = store::hotpath_counters();
        assert_eq!(work.odb_frontier_visits, n);
        assert_eq!(work.rev_list_tree_reads, 2);
        assert_eq!(work.rev_list_blob_reads, 1);
        assert_eq!(
            u32::from_be_bytes(pack.data[8..12].try_into()?) as usize,
            n + 3
        );
        // Every negative tip includes the same subtrees and half the commits.
        // Positive tips must stop where they meet the excluded half.
        let cutoff = tips
            .split(|&byte| byte == b'\n')
            .nth(n / 2)
            .ok_or("missing exclusion")?;
        let mut input = tips.clone();
        for _ in 0..n {
            input.push(b'^');
            input.extend_from_slice(cutoff);
            input.push(b'\n');
        }
        store::reset_hotpath_counters();
        let pack = repo.pack_objects(
            input.as_slice(),
            PackOptions {
                revisions: true,
                no_bitmap: true,
                ..Default::default()
            },
        )?;
        let work = store::hotpath_counters();
        assert_eq!(work.odb_frontier_visits, n);
        assert_eq!(work.rev_list_tree_reads, 2);
        assert_eq!(work.rev_list_blob_reads, 0);
        assert_eq!(
            u32::from_be_bytes(pack.data[8..12].try_into()?) as usize,
            n / 2
        );
    }
    Ok(())
}

#[derive(Default)]
struct Counter {
    bytes: usize,
    largest: usize,
    stop: Option<usize>,
}
impl Write for Counter {
    fn write(&mut self, chunk: &[u8]) -> io::Result<usize> {
        if self.stop.is_some_and(|limit| self.bytes >= limit) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "consumer stopped",
            ));
        }
        self.largest = self.largest.max(chunk.len());
        self.bytes += chunk.len();
        Ok(chunk.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn streaming_sinks_are_chunked_and_propagate_errors() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main"])?;
    let mut seed = 21u32;
    let data: Vec<_> = (0..256 * 1024)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect();
    fs::write(root.join("data"), &data)?;
    git(root, &["add", "data"])?;
    git(root, &["commit", "-m", "data"])?;
    let repo = Repository::discover_history(root)?;
    for format in [ArchiveFormat::Tar, ArchiveFormat::TarGz, ArchiveFormat::Zip] {
        let stream = |out: &mut Counter| {
            repo.archive_into(
                BStr::new(b"HEAD"),
                b"",
                &[],
                format,
                ArchiveOptions::default(),
                out,
            )
        };
        let mut sink = Counter::default();
        stream(&mut sink)?;
        assert!(sink.bytes > data.len() && sink.largest <= 64 * 1024);
        let mut stopped = Counter {
            stop: Some(1024),
            ..Default::default()
        };
        assert!(
            matches!(stream(&mut stopped), Err(rgit_core::Error::Io(e)) if e.kind() == io::ErrorKind::BrokenPipe)
        );
        assert!(stopped.bytes < sink.bytes);
        let mut refused = Counter::default();
        let result = repo.archive_into(
            BStr::new(b"HEAD"),
            b"snapshot/",
            &[b"data".to_vec(), b"absent".to_vec()],
            format,
            ArchiveOptions::default(),
            &mut refused,
        );
        assert!(matches!(result, Err(rgit_core::Error::InvalidPath(_))));
        assert_eq!(refused.bytes, 0);
    }
    Ok(())
}

#[test]
fn local_verification_rejects_bad_trailers_and_rechecks_crc_and_id() -> Result {
    for (format, hash) in [("sha1", HashKind::Sha1), ("sha256", HashKind::Sha256)] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-b", "main", "--object-format", format])?;
        fs::write(root.join("file"), "body")?;
        git(root, &["add", "file"])?;
        git(root, &["commit", "-m", "source"])?;
        git(root, &["repack", "-ad"])?;
        let path = fs::read_dir(root.join(".git/objects/pack"))?
            .filter_map(|f| f.ok())
            .map(|f| f.path())
            .find(|p| p.extension().is_some_and(|ext| ext == "idx"))
            .ok_or("missing index")?;
        let pristine = fs::read(&path)?;
        let copy = root.join("copy.idx");
        fs::write(&copy, &pristine)?;
        fs::write(
            copy.with_extension("pack"),
            fs::read(path.with_extension("pack"))?,
        )?;
        let path = copy;
        let width = hash.byte_len();
        let count = u32::from_be_bytes(pristine[1028..1032].try_into()?) as usize;
        assert_eq!(verify_local_pack(&path, hash)?.records().count(), count);
        for at in [1032 + width - 1, 1032 + count * width, pristine.len() - 1] {
            let mut bad = pristine.clone();
            bad[at] ^= 1;
            if at < pristine.len() - width {
                let end = bad.len() - width;
                let sum = match hash {
                    HashKind::Sha1 => sha1dc::digest(&bad[..end])
                        .map_err(|_| "digest")?
                        .as_bytes()
                        .to_vec(),
                    HashKind::Sha256 => {
                        use sha2::Digest;
                        sha2::Sha256::digest(&bad[..end]).to_vec()
                    }
                };
                bad[end..].copy_from_slice(&sum);
            }
            fs::write(&path, bad)?;
            assert!(verify_local_pack(&path, hash).is_err());
        }
        fs::write(&path, pristine)?;
        let pack = path.with_extension("pack");
        let mut data = fs::read(&pack)?;
        *data.last_mut().ok_or("empty pack")? ^= 1;
        fs::write(&pack, data)?;
        assert!(verify_local_pack(&path, hash).is_err());
    }
    Ok(())
}

/// Small independent stored-DEFLATE records put the pack one object over
/// the transfer ceiling without generating hundreds of thousands of files.
#[test]
fn local_pack_above_transfer_count_is_verified_but_ingress_stays_bounded() -> Result {
    const COUNT: u32 = 262_145;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main", "--object-format=sha1"])?;
    let mut bytes = b"PACK\0\0\0\x02".to_vec();
    bytes.extend_from_slice(&COUNT.to_be_bytes());
    for n in 0..COUNT {
        let data = n.to_be_bytes();
        // Type blob, four bytes, zlib header and one literal DEFLATE block.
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
    let digest = sha1dc::digest(&bytes).map_err(|_| "digest")?;
    bytes.extend_from_slice(digest.as_bytes());
    let path = root.join("many.pack");
    fs::write(&path, &bytes)?;
    git(root, &["index-pack", "--threads=1", "many.pack"])?;
    let verified = verify_local_pack(&path, HashKind::Sha1)?;
    let mut count = 0;
    for record in verified.records() {
        let record = record?;
        assert_eq!(record.size, 4);
        assert_eq!(record.offset, 12 + u64::from(count) * 16);
        count += 1u32;
    }
    assert_eq!(count, COUNT);
    let repo = Repository::discover_history(root)?;
    let err = repo
        .unpack_objects(bytes.as_slice(), true, false)
        .err()
        .ok_or("untrusted decoder accepted the over-limit count")?;
    assert!(err.to_string().contains("pack object count"), "{err}");
    let err =
        rgit_core::maintenance::pack_plumbing::verify_index_pack(&path, HashKind::Sha1, false)
            .err()
            .ok_or("index-pack --verify accepted the over-limit count")?;
    assert!(err.to_string().contains("pack object count"), "{err}");
    Ok(())
}

fn zip_member(bytes: &[u8], name: &[u8]) -> Result<Vec<u8>> {
    use zlib_rs::{Inflate, InflateFlush, Status};
    let mut rest = bytes;
    while rest.starts_with(b"PK\x03\x04") {
        let method = u16::from_le_bytes(rest[8..10].try_into()?);
        let crc = u32::from_le_bytes(rest[14..18].try_into()?);
        let packed = u32::from_le_bytes(rest[18..22].try_into()?) as usize;
        let size = u32::from_le_bytes(rest[22..26].try_into()?) as usize;
        let path = u16::from_le_bytes(rest[26..28].try_into()?) as usize;
        let extra = u16::from_le_bytes(rest[28..30].try_into()?) as usize;
        let start = 30 + path + extra;
        if &rest[30..30 + path] == name {
            let payload = &rest[start..start + packed];
            let data = match method {
                0 => payload.to_vec(),
                8 => {
                    let mut stream = Inflate::new(false, 15);
                    let mut body = vec![0; size + 1];
                    let status = stream
                        .decompress(payload, &mut body, InflateFlush::Finish)
                        .map_err(|_| "invalid raw deflate")?;
                    assert_eq!(status, Status::StreamEnd);
                    assert_eq!(stream.total_out() as usize, size);
                    assert_eq!(stream.total_in() as usize, packed);
                    body.truncate(size);
                    body
                }
                _ => return Err("unexpected ZIP compression".into()),
            };
            assert_eq!(crc32fast::hash(&data), crc);
            return Ok(data);
        }
        rest = &rest[start + packed..];
    }
    Err("missing ZIP member".into())
}

#[test]
fn zip_export_subst_preserves_the_full_commit_id_and_crc() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-b", "main", "--object-format", hash])?;
        fs::write(root.join(".gitattributes"), "version export-subst\n")?;
        fs::write(root.join("version"), "$Format:%H$\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-m", "version"])?;
        let want = git(root, &["archive", "--format=zip", "HEAD"])?.stdout;
        let repo = Repository::discover_history(root)?;
        let mut got = Vec::new();
        repo.archive_into(
            BStr::new(b"HEAD"),
            b"",
            &[],
            ArchiveFormat::Zip,
            ArchiveOptions::default(),
            &mut got,
        )?;
        let version = git(root, &["rev-parse", "HEAD"])?.stdout;
        for archive in [&want, &got] {
            assert_eq!(zip_member(archive, b"version")?, version);
        }
    }
    Ok(())
}
