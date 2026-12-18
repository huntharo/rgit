//! Exercise the actual repack and local receive paths on independent Git packs.
use crate::support::{Result, git};
use rgit_core::store::{HotpathCounters, hotpath_counters, reset_hotpath_counters};
use std::{fs, path::Path};

const REPACK: &[&str] = &["repack", "-ad", "--write-midx", "--write-bitmap-index"];

fn run(root: &Path, args: &[&str]) -> HotpathCounters {
    reset_hotpath_counters();
    let output = rgit_cli::run_in_process(rgit_cli::RunRequest {
        cwd: root.to_owned(),
        args: args.iter().map(Into::into).collect(),
        env: vec![
            ("GIT_CONFIG_NOSYSTEM".into(), Some("1".into())),
            (
                "GIT_CONFIG_GLOBAL".into(),
                Some(root.join("no-config").into_os_string()),
            ),
        ],
        stdin: vec![],
    });
    assert_eq!(
        output.status_code,
        0,
        "{args:?} {}",
        String::from_utf8_lossy(&output.stderr)
    );
    hotpath_counters()
}

#[test]
fn bitmap_repack_and_initial_push_bound_record_reads() -> Result {
    for n in [16, 32, 64] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-b", "main"])?;
        for i in 0..n {
            let dir = root.join(i.to_string());
            fs::create_dir(&dir)?;
            fs::write(dir.join("item"), format!("entry {i}"))?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-m", "base"])?;
        git(root, &["repack", "-ad", "--window=0"])?;
        let count = n * 2 + 2;
        let remote = tempfile::tempdir()?;
        git(remote.path(), &["init", "--bare", "-b", "main"])?;
        let push = run(
            root,
            &[
                "push",
                remote.path().to_str().ok_or("non-UTF8 path")?,
                "main",
            ],
        );
        let repack = run(root, REPACK);
        eprintln!("{count} objects, push {push:?}, repack {repack:?}");
        assert_eq!(push.pack_verifies, 2);
        assert!((2 * count..=3 * count + 4).contains(&push.pack_record_reads));
        assert_eq!(repack.pack_verifies, 1);
        // The retained pack is verified once. Reading the tip to peel it
        // is fine, reading the entire tree again to build the bitmap isn't.
        assert!((count..=count + 4).contains(&repack.pack_record_reads));
        git(root, &["multi-pack-index", "verify"])?;
        git(root, &["rev-list", "--test-bitmap", "HEAD"])?;
        git(remote.path(), &["fsck", "--strict"])?;
        assert_eq!(
            git(root, &["rev-parse", "HEAD"])?.stdout,
            git(remote.path(), &["rev-parse", "HEAD"])?.stdout
        );
    }
    Ok(())
}

// Build more than one scan batch, including distinct large full objects.
// Keep the fixture off the filesystem until Git writes its pack.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn indexed_transfer_bounds_memory_and_rejects_swapped_blob_rows() -> Result {
    use crate::support::{git_command, rgit_subprocess};
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-b", "main", "--object-format=sha1"])?;
    let mut child = git_command(root)
        .args(["fast-import", "--quiet", "--depth=0"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut pipe = std::io::BufWriter::new(child.stdin.take().ok_or("no import pipe")?);
    writeln!(
        pipe,
        "commit refs/heads/main\ncommitter Test <test@example.invalid> 1712345678 +0000\ndata 4\ntest"
    )?;
    let mut data = vec![b'x'; 32 * 1024];
    for i in 0u32..4352 {
        data[..4].copy_from_slice(&i.to_be_bytes());
        writeln!(pipe, "M 100644 inline item{i:04}\ndata {}", data.len())?;
        pipe.write_all(&data)?;
        writeln!(pipe)?;
    }
    writeln!(pipe, "\ndone")?;
    drop(pipe);
    assert!(child.wait()?.success());
    let remote = tempfile::tempdir()?;
    git(
        remote.path(),
        &["init", "--bare", "-b", "main", "--object-format=sha1"],
    )?;
    let url = remote.path().to_str().ok_or("non-UTF8 path")?;
    let push = ["push", url, "main"];
    for (step, args) in [push.as_slice(), REPACK, push.as_slice()]
        .into_iter()
        .enumerate()
    {
        if step == 2 {
            // Exercise incremental selection and parallel authentication
            // of the 136 MiB receiver snapshot after bitmap repack.
            let tree = git(root, &["rev-parse", "HEAD^{tree}"])?.stdout;
            let tip = git(
                root,
                &[
                    "commit-tree",
                    std::str::from_utf8(&tree)?.trim(),
                    "-p",
                    "HEAD",
                    "-m",
                    "next",
                ],
            )?
            .stdout;
            git(
                root,
                &[
                    "update-ref",
                    "refs/heads/main",
                    std::str::from_utf8(&tip)?.trim(),
                ],
            )?;
        }
        let result = Command::new("python3").current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM","1").env("GIT_CONFIG_GLOBAL",root.join("no-config"))
            .args(["-c",r#"import resource, subprocess, sys
subprocess.run(sys.argv[1:], check=True, stdout=subprocess.DEVNULL)
print(resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss // (1024 if sys.platform == 'darwin' else 1))"#])
            .arg(env!("CARGO_BIN_EXE_rgit")).args(args).output()?;
        assert!(
            result.status.success(),
            "{args:?} {}",
            String::from_utf8_lossy(&result.stderr)
        );
        let kib = std::str::from_utf8(&result.stdout)?.trim().parse::<u64>()?;
        eprintln!("{args:?} peak {kib} KiB");
        let limit = if step == 2 { 96 } else { 128 };
        assert!((1..limit * 1024).contains(&kib), "{args:?} peak {kib} KiB");
    }
    git(remote.path(), &["fsck", "--strict"])?;
    // The loose tip can be walked independently of the bitmap.
    // A broken bitmap must still veto the update before publication.
    let bitmap = fs::read_dir(root.join(".git/objects/pack"))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .find(|path| path.extension().is_some_and(|ext| ext == "bitmap"))
        .ok_or("missing bitmap")?;
    let mut raw = fs::read(&bitmap)?;
    *raw.last_mut().ok_or("empty bitmap")? ^= 1;
    fs::write(&bitmap, raw)?;
    let rejected = rgit_subprocess(root, &["push", url, "main:refs/heads/rejected"])?;
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("bitmap"));
    assert!(
        git(remote.path(), &["for-each-ref", "refs/heads/rejected"])?
            .stdout
            .is_empty()
    );
    // Swap offsets and CRCs of two full blobs, leaving both the pack
    // trailer and the recomputed index checksum valid. Only reconstructing
    // and hashing the objects can expose the false ID assignments.
    let script = r#"import pathlib, hashlib, subprocess
directory = pathlib.Path('.git/objects/pack')
idx, = directory.glob('*.idx')
data = bytearray(idx.read_bytes())
n = int.from_bytes(data[1028:1032], 'big')
oids = [bytes.fromhex(subprocess.check_output(['git','rev-parse', 'HEAD:item%04d'%i]).decode().strip()) for i in [1,2]]
a,b = [(data.index(oid,1032)-1032)//20 for oid in oids]
for start in (1032+20*n,1032+24*n):
    x,y = start+4*a,start+4*b
    data[x:x+4],data[y:y+4] = data[y:y+4],data[x:x+4]
data[-20:] = hashlib.sha1(data[:-20]).digest()
idx.unlink()
idx.write_bytes(data)
for path in directory.glob('multi-pack-index*'):
    path.unlink()
for path in directory.glob('*.rev'):
    path.unlink()"#;
    assert!(
        Command::new("python3")
            .current_dir(root)
            .args(["-c", script])
            .status()?
            .success()
    );
    let empty = tempfile::tempdir()?;
    git(
        empty.path(),
        &["init", "--bare", "-b", "main", "--object-format=sha1"],
    )?;
    let push = [
        "push",
        empty.path().to_str().ok_or("non-UTF8 path")?,
        "main",
    ];
    for args in [push.as_slice(), REPACK] {
        let out = rgit_subprocess(root, args)?;
        let diagnostic = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && diagnostic.contains("object does not match"),
            "{diagnostic}"
        );
    }
    assert_eq!(fs::read_dir(empty.path().join("objects/pack"))?.count(), 0);
    assert!(git(empty.path(), &["for-each-ref"])?.stdout.is_empty());
    Ok(())
}

#[test]
fn initial_push_reconstructs_each_blob_delta_once() -> Result {
    use rgit_core::store::odb::{odb_perf_counters, reset_odb_perf_counters};
    for (format, offsets) in [
        ("--object-format=sha1", "true"),
        ("--object-format=sha256", "false"),
    ] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-b", "main", format])?;
        git(root, &["config", "repack.useDeltaBaseOffset", offsets])?;
        let mut data: Vec<_> = (0..32768u32)
            .map(|i| i.wrapping_mul(2654435761).to_be_bytes()[0])
            .collect();
        for i in 0..16 {
            data[1024 * i] ^= 1;
            fs::write(root.join(format!("f{i}")), &data)?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-m", "related blobs"])?;
        git(root, &["repack", "-ad", "--window=32", "--depth=10"])?;
        let idx = fs::read_dir(root.join(".git/objects/pack"))?
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|ext| ext == "idx"))
            .ok_or("missing pack index")?;
        let listing = String::from_utf8(
            git(
                root,
                &["verify-pack", "-v", idx.to_str().ok_or("non-UTF8 index")?],
            )?
            .stdout,
        )?;
        let deltas = listing
            .lines()
            .filter(|row| {
                row.split_whitespace().nth(1) == Some("blob") && row.split_whitespace().count() == 7
            })
            .count();
        assert!(deltas > 0, "{listing}");
        let remote = tempfile::tempdir()?;
        git(remote.path(), &["init", "--bare", "-b", "main", format])?;
        reset_odb_perf_counters();
        let push = run(
            root,
            &[
                "push",
                remote.path().to_str().ok_or("non-UTF8 path")?,
                "main",
            ],
        );
        assert_eq!(push.packed_objects, 0);
        assert_eq!(odb_perf_counters().delta_applies, deltas);
        git(remote.path(), &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(all(unix, debug_assertions))]
#[test]
fn synced_pack_is_renamed_under_its_publication_lock() -> Result {
    use crate::lifecycle_support::crash::Paused;
    use std::{os::unix::fs::MetadataExt, process::Command};
    for collision in [false, true] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-b", "main", "--object-format=sha1"])?;
        git(root, &["commit", "--allow-empty", "-m", "base"])?;
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
        cmd.current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-config"))
            .args(REPACK);
        let paused = Paused::spawn(&mut cmd, "maintenance.temp-pack-synced")?;
        let dir = root.join(".git/objects/pack");
        assert!(!dir.join("multi-pack-index.lock").exists());
        assert!(!root.join(".git/objects/rgit-maintenance.lock").exists());
        let staged = fs::read_dir(&dir)?
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .find(|e| e.file_name().to_string_lossy().starts_with(".rgit-pack-"))
            .ok_or("missing private pack")?
            .path()
            .join("pack");
        let bytes = fs::read(&staged)?;
        let inode = fs::metadata(&staged)?.ino();
        let hash = rgit_core::ObjectId::Sha1(bytes[bytes.len() - 20..].try_into()?);
        let pack = dir.join(format!("pack-{hash}.pack"));
        let lock = pack.with_extension("pack.lock");
        if collision {
            fs::write(&lock, b"other writer")?;
        }
        let out = paused.release()?;
        if collision {
            assert!(!out.status.success());
            assert_eq!(fs::read(lock)?, b"other writer");
            assert!(!pack.exists() && !pack.with_extension("idx").exists());
        } else {
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(fs::metadata(pack)?.ino(), inode);
            assert!(!lock.exists());
        }
        assert!(!staged.exists());
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn initial_push_reuse_filters_absent_loose_copies_by_shard() -> Result {
    use rgit_core::store::odb::{odb_perf_counters, reset_odb_perf_counters};
    for n in [10, 100] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-b", "main", "--object-format=sha1"])?;
        for i in 0..n {
            fs::write(root.join(format!("item{i}")), format!("{i}\n"))?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-m", "base"])?;
        git(root, &["repack", "-ad", "--window=0"])?;
        // A loose fanout directory alone cannot justify one lstat per
        // selected object. All indexed blob IDs should be Bloom negatives.
        for i in 0..256 {
            fs::create_dir_all(root.join(format!(".git/objects/{i:02x}")))?;
        }
        let remote = tempfile::tempdir()?;
        git(
            remote.path(),
            &["init", "--bare", "-b", "main", "--object-format=sha1"],
        )?;
        reset_odb_perf_counters();
        let push = run(
            root,
            &[
                "push",
                remote.path().to_str().ok_or("non-UTF8 path")?,
                "main",
            ],
        );
        let work = odb_perf_counters();
        assert!(work.loose_bloom_skips >= n, "{work:?}");
        assert!(work.loose_probes <= 8, "{work:?}");
        assert!(push.pack_record_reads <= 3 * (n + 2) + 4);
        assert_eq!(push.pack_verifies, 2);
        git(remote.path(), &["fsck", "--strict"])?;
    }
    Ok(())
}
