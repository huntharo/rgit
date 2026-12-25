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
            // Exercise incremental selection over the 136 MiB receiver
            // snapshot after bitmap repack. The new commit keeps the
            // published tree, so none of it is read again.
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
        let limit = match step {
            2 if cfg!(all(target_os = "linux", debug_assertions)) => 64,
            2 => 48,
            _ => 128,
        };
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

/// A work tree whose unchanged `cold` directory holds `files` blobs beside
/// one small `hot` directory. Returns the repository and the base commit.
fn snapshot_fixture(root: &Path, format: &str, files: usize) -> Result<String> {
    fs::create_dir(root)?;
    git(root, &["init", "-b", "main", "--object-format", format])?;
    for i in 0..files {
        let dir = root.join("cold").join((i / 64).to_string());
        fs::create_dir_all(&dir)?;
        fs::write(dir.join(i.to_string()), format!("cold {i}\n"))?;
    }
    fs::create_dir(root.join("hot"))?;
    fs::write(root.join("hot/file"), "one\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    Ok(
        String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
            .trim()
            .to_owned(),
    )
}

fn bare(path: &Path, format: &str) -> Result<String> {
    fs::create_dir(path)?;
    git(
        path,
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            "--object-format",
            format,
        ],
    )?;
    Ok(path.to_str().ok_or("non-UTF8 path")?.to_owned())
}

fn validated(root: &Path, args: &[&str]) -> rgit_core::transport::ValidationCounters {
    rgit_core::transport::reset_validation_counters();
    run(root, args);
    rgit_core::transport::validation_counters()
}

// The receiver's unchanged snapshot grows 64-fold beside the changed path.
// Validation must do identical, small work at every size: it compares the
// changed directories with the published tip and reads nothing else.
#[test]
fn incremental_transfer_validation_ignores_the_published_snapshot() -> Result {
    for format in ["sha1", "sha256"] {
        let mut work = Vec::new();
        for files in [64, 512, 4096] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path().join("work");
            snapshot_fixture(&root, format, files)?;
            let remote = tmp.path().join("remote");
            let url = bare(&remote, format)?;
            git(&root, &["push", "-q", &url, "main"])?;
            git(tmp.path(), &["clone", "-q", &url, "reader"])?;
            let reader = tmp.path().join("reader");
            for packed in [&remote, &reader] {
                git(packed, &["repack", "-adq"])?;
            }
            fs::write(root.join("hot/file"), "two\n")?;
            git(&root, &["commit", "-qam", "next"])?;
            let push = validated(&root, &["push", &url, "main"]);
            let fetch = validated(&reader, &["fetch", "origin"]);
            eprintln!("{format} {files} files: push {push:?}, fetch {fetch:?}");
            for counters in [push, fetch] {
                // Nothing in the unchanged snapshot is hashed again.
                assert_eq!(counters.existing_blob_checks, 0);
                // The commit, two trees and blob, their published parent
                // and its root, and the unchanged sibling directory.
                assert!((4..=8).contains(&counters.rows), "{counters:?}");
                // The common commit, its root tree and the changed subtree.
                assert_eq!(counters.existing_reads, 3, "{counters:?}");
                assert!((1..=2).contains(&counters.aligned_trees), "{counters:?}");
                assert!(counters.published >= 2, "{counters:?}");
            }
            work.push((push, fetch));
            let tip = git(&root, &["rev-parse", "HEAD"])?.stdout;
            assert_eq!(git(&remote, &["rev-parse", "main"])?.stdout, tip);
            assert_eq!(git(&reader, &["rev-parse", "origin/main"])?.stdout, tip);
            for checked in [&remote, &reader] {
                git(checked, &["fsck", "--strict", "--no-dangling"])?;
            }
        }
        assert!(work.windows(2).all(|pair| pair[0] == pair[1]), "{work:?}");
    }
    Ok(())
}

// Sharing a path with the published tip is the only exemption. A blob the
// receiver holds elsewhere is still hashed, and a damaged one is refused.
#[cfg(unix)]
#[test]
fn incremental_push_authenticates_objects_outside_published_paths() -> Result {
    use crate::support::rgit_subprocess;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("work");
    snapshot_fixture(&root, "sha1", 64)?;
    let remote = tmp.path().join("remote");
    let url = bare(&remote, "sha1")?;
    // Fewer than 100 objects: C Git stores this push loose, so one object
    // can be replaced below.
    git(&root, &["push", "-q", &url, "main"])?;
    git(&root, &["mv", "cold/0/7", "hot/moved"])?;
    git(&root, &["commit", "-qm", "move"])?;
    let moved = validated(&root, &["push", &url, "main"]);
    assert_eq!(moved.existing_blob_checks, 1, "{moved:?}");
    git(&remote, &["fsck", "--strict", "--no-dangling"])?;
    let published = git(&remote, &["rev-parse", "main"])?.stdout;

    let blob = String::from_utf8(git(&root, &["rev-parse", "HEAD:cold/0/8"])?.stdout)?;
    let blob = blob.trim();
    let loose = remote.join("objects").join(&blob[..2]).join(&blob[2..]);
    assert!(loose.is_file(), "the receiver's copy is not loose");
    let script = "import sys, zlib, os\n\
        os.unlink(sys.argv[1])\n\
        open(sys.argv[1], 'wb').write(zlib.compress(b'blob 5\\0evil\\n'))";
    assert!(
        std::process::Command::new("python3")
            .args(["-c", script])
            .arg(&loose)
            .status()?
            .success()
    );
    git(&root, &["mv", "cold/0/8", "hot/again"])?;
    git(&root, &["commit", "-qm", "move damaged"])?;
    let refused = rgit_subprocess(&root, &["push", &url, "main"])?;
    assert!(
        !refused.status.success(),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert_eq!(git(&remote, &["rev-parse", "main"])?.stdout, published);
    Ok(())
}

// New commits fork from history the receiver published only under a
// packed tag. Holding that ref's lock lets the push end its walk there.
// When another writer holds the lock, the push still succeeds by checking
// the tagged history itself, and leaves the foreign lock alone.
#[test]
fn push_from_a_packed_tag_ends_at_the_pinned_ref() -> Result {
    for (format, annotated) in [("sha1", false), ("sha256", true)] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("work");
        let base = snapshot_fixture(&root, format, 64)?;
        for i in 0..8 {
            fs::write(root.join(format!("cold/0/{i}")), format!("warm {i}\n"))?;
            git(&root, &["commit", "-qam", "release work"])?;
        }
        if annotated {
            git(&root, &["tag", "-am", "release", "release"])?;
        } else {
            git(&root, &["tag", "release"])?;
        }
        fs::write(root.join("hot/file"), "two\n")?;
        git(&root, &["commit", "-qam", "next"])?;
        let tip = git(&root, &["rev-parse", "HEAD"])?.stdout;
        for contested in [false, true] {
            let remote = tmp.path().join(format!("remote-{contested}"));
            let url = tagged_receiver(&root, &remote, format, &base)?;
            let lock = remote.join("refs/tags/release.lock");
            if contested {
                fs::create_dir_all(remote.join("refs/tags"))?;
                fs::write(&lock, "")?;
            }
            let counters = validated(&root, &["push", &url, "main"]);
            eprintln!("{format} contested {contested}: {counters:?}");
            assert_eq!(git(&remote, &["rev-parse", "main"])?.stdout, tip);
            if contested {
                assert_eq!(counters.existing_blob_checks, 8, "{counters:?}");
                assert!(lock.exists());
                fs::remove_file(&lock)?;
            } else {
                assert_eq!(counters.existing_blob_checks, 0, "{counters:?}");
                assert!(counters.existing_reads <= 3, "{counters:?}");
                assert!(!lock.exists());
            }
            git(&remote, &["fsck", "--strict", "--no-dangling"])?;
            let tag = git(&root, &["rev-parse", "release"])?.stdout;
            assert_eq!(git(&remote, &["rev-parse", "release"])?.stdout, tag);
        }
    }
    Ok(())
}

fn text(output: std::process::Output) -> Result<String> {
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn refs(repo: &Path, scope: &[&str]) -> Result<String> {
    let mut args = vec!["for-each-ref", "--format=%(refname) %(objectname)"];
    args.extend(scope);
    text(git(repo, &args)?)
}

/// Every object reachable from any ref, as C Git enumerates them.
fn closure(repo: &Path) -> Result<Vec<String>> {
    let listed = text(git(
        repo,
        &["rev-list", "--objects", "--no-object-names", "--all"],
    )?)?;
    let mut ids: Vec<_> = listed.lines().map(str::to_owned).collect();
    ids.sort_unstable();
    Ok(ids)
}

/// Store one object of `from` in `to` as an unreferenced loose object,
/// without anything it names.
fn plant(from: &Path, to: &Path, id: &str) -> Result {
    use crate::support::git_command;
    use std::{io::Write, process::Stdio};
    let kind = text(git(from, &["cat-file", "-t", id])?)?;
    let body = git(from, &["cat-file", &kind, id])?.stdout;
    let mut child = git_command(to)
        .args(["hash-object", "-w", "-t", &kind, "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("no pipe")?.write_all(&body)?;
    let written = child.wait_with_output()?;
    assert!(written.status.success());
    assert_eq!(text(written)?, id);
    Ok(())
}

fn loose_path(repo: &Path, id: &str) -> std::path::PathBuf {
    let objects = if repo.join("objects").is_dir() {
        repo.join("objects")
    } else {
        repo.join(".git/objects")
    };
    objects.join(&id[..2]).join(&id[2..])
}

// The receiver holds a tree whose children it never stored. C Git selects
// by reachability from refs and is unaffected. A pack pruned by receiver
// membership leaves those children out, so the transfer must notice and
// select again. Before PWR-919 both directions failed permanently.
#[test]
fn transfers_succeed_when_the_receiver_holds_a_tree_without_its_closure() -> Result {
    for format in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("work");
        snapshot_fixture(&root, format, 8)?;
        let remote = tmp.path().join("remote");
        let url = bare(&remote, format)?;
        git(&root, &["push", "-q", &url, "main"])?;
        git(tmp.path(), &["clone", "-q", &url, "reader"])?;
        let reader = tmp.path().join("reader");
        fs::create_dir_all(root.join("new/deep"))?;
        fs::write(root.join("new/deep/file"), "deep\n")?;
        fs::write(root.join("new/file"), "new\n")?;
        git(&root, &["add", "."])?;
        git(&root, &["commit", "-qm", "next"])?;
        let tree = text(git(&root, &["rev-parse", "HEAD:new"])?)?;
        for holder in [&remote, &reader] {
            plant(&root, holder, &tree)?;
        }
        run(&root, &["push", &url, "main"]);
        run(&reader, &["fetch", "origin"]);
        let tip = git(&root, &["rev-parse", "HEAD"])?.stdout;
        assert_eq!(git(&remote, &["rev-parse", "main"])?.stdout, tip);
        assert_eq!(git(&reader, &["rev-parse", "origin/main"])?.stdout, tip);
        for checked in [&remote, &reader] {
            git(checked, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

const DIRS: [&str; 4] = ["", "a", "a/b", "c"];

fn random_path(rng: &mut SplitMix64) -> String {
    let dir = DIRS[rng.below(DIRS.len())];
    let name = format!("f{}", rng.below(4));
    if dir.is_empty() {
        name
    } else {
        format!("{dir}/{name}")
    }
}

/// Make room for a file at `path`, replacing a file that stands where one
/// of its directories belongs.
fn make_room(root: &Path, path: &str) -> Result {
    let mut dir = root.to_owned();
    let parts: Vec<_> = path.split('/').collect();
    for part in &parts[..parts.len() - 1] {
        dir.push(part);
        if dir.is_file() {
            fs::remove_file(&dir)?;
        }
    }
    fs::create_dir_all(&dir)?;
    Ok(())
}

/// One commit of random edits over a small universe of paths and contents:
/// writes, deletions, moves, restored contents and a directory that turns
/// into a file and back.
fn random_commit(rng: &mut SplitMix64, root: &Path) -> Result {
    for _ in 0..1 + rng.below(3) {
        let path = random_path(rng);
        let full = root.join(&path);
        match rng.below(7) {
            0..=2 => {
                make_room(root, &path)?;
                fs::write(&full, format!("content {}\n", rng.below(6)))?;
            }
            3 => {
                if full.is_file() {
                    fs::remove_file(&full)?;
                }
            }
            4 | 5 => {
                let to = random_path(rng);
                if full.is_file() && !root.join(&to).exists() {
                    make_room(root, &to)?;
                    fs::rename(&full, root.join(&to))?;
                }
            }
            _ => {
                let flat = root.join("c");
                if flat.is_dir() {
                    fs::remove_dir_all(&flat)?;
                    fs::write(&flat, "flat\n")?;
                } else if flat.is_file() {
                    fs::remove_file(&flat)?;
                }
            }
        }
    }
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-q", "--allow-empty", "-m", "step"])?;
    Ok(())
}

/// A random published history, a random increment, and optionally objects
/// the receiver holds without their closures or in damaged form. C Git
/// transfers the same increment into twin repositories and judges the
/// result: equal refs, equal reachable objects and a strict fsck. A push
/// may never publish refs that depend on a damaged copy.
fn seeded_transfer(seed: u64, format: &str) -> Result {
    use crate::support::rgit_subprocess;
    let mut rng = SplitMix64(seed);
    let tmp = tempfile::tempdir()?;
    let top = tmp.path();
    let work = top.join("work");
    fs::create_dir(&work)?;
    git(&work, &["init", "-qb", "main", "--object-format", format])?;
    fs::write(work.join("seed"), format!("{seed}\n"))?;
    let base = 2 + rng.below(4);
    for _ in 0..base {
        random_commit(&mut rng, &work)?;
    }
    if rng.below(2) == 0 {
        // An unchanged gitlink names no object in either repository.
        let id = text(git(&work, &["rev-parse", "HEAD"])?)?;
        let entry = format!("160000,{id},link");
        fs::create_dir(work.join("link"))?;
        git(&work, &["update-index", "--add", "--cacheinfo", &entry])?;
        git(&work, &["commit", "-qm", "link"])?;
    }
    let tagged = format!("HEAD~{}", rng.below(base));
    match rng.below(3) {
        0 => {}
        1 => drop(git(&work, &["tag", "v1", &tagged])?),
        _ => drop(git(&work, &["tag", "-am", "v1", "v1", &tagged])?),
    }
    if rng.below(2) == 0 {
        let side = format!("HEAD~{}", rng.below(base));
        git(&work, &["branch", "side", &side])?;
    }
    // rev-list --not only approximates an object difference. Compare the
    // complete listings, or a hazard could strike a published object.
    let old = closure(&work)?;
    let layout = rng.below(4);
    let receivers = ["actual", "oracle"].map(|name| top.join(name));
    let readers = ["reader-actual", "reader-oracle"].map(|name| top.join(name));
    for (receiver, reader) in receivers.iter().zip(&readers) {
        let url = bare(receiver, format)?;
        git(
            &work,
            &[
                "push",
                "-q",
                &url,
                "refs/heads/*:refs/heads/*",
                "refs/tags/*:refs/tags/*",
            ],
        )?;
        let reader = reader.to_str().ok_or("non-UTF8 path")?;
        git(top, &["clone", "-q", &url, reader])?;
        if layout & 1 != 0 {
            git(receiver, &["repack", "-adq"])?;
        }
        if layout & 2 != 0 {
            git(receiver, &["pack-refs", "--all"])?;
        }
    }

    let more = 1 + rng.below(3);
    match rng.below(5) {
        0 => {}
        1 => {
            let from = if rng.below(2) == 0 && work.join(".git/refs/tags/v1").exists() {
                "v1".to_owned()
            } else {
                format!("HEAD~{}", rng.below(base))
            };
            git(&work, &["checkout", "-q", "-B", "topic", &from])?;
        }
        2 => {
            let back = format!("HEAD~{}", 1 + rng.below(base - 1));
            git(&work, &["reset", "-q", "--hard", &back])?;
        }
        3 => {
            let from = format!("HEAD~{}", rng.below(base));
            git(&work, &["checkout", "-q", "-B", "topic", &from])?;
            random_commit(&mut rng, &work)?;
            git(&work, &["checkout", "-q", "main"])?;
            random_commit(&mut rng, &work)?;
            git(&work, &["merge", "-q", "-s", "ours", "--no-edit", "topic"])?;
        }
        _ => {
            random_commit(&mut rng, &work)?;
            git(&work, &["tag", "-am", "v2", "v2"])?;
        }
    }
    for _ in 0..more {
        random_commit(&mut rng, &work)?;
    }
    let names = text(git(
        &work,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads",
            "refs/tags",
        ],
    )?)?;
    let specs: Vec<_> = names
        .lines()
        .map(|name| format!("+{name}:{name}"))
        .collect();
    let fresh = closure(&work)?;
    let fresh: Vec<_> = fresh
        .iter()
        .filter(|id| old.binary_search(id).is_err())
        .map(String::as_str)
        .collect();

    let [actual, oracle] = &receivers;
    let hazard = rng.below(4);
    let mut damaged = None;
    if hazard >= 2 && !fresh.is_empty() {
        for _ in 0..1 + rng.below(3) {
            plant(&work, actual, fresh[rng.below(fresh.len())])?;
        }
        let blobs: Vec<_> = fresh
            .iter()
            .filter(|id| {
                git(&work, &["cat-file", "-t", id]).is_ok_and(|kind| kind.stdout == b"blob\n")
            })
            .collect();
        if hazard == 3 && !blobs.is_empty() {
            let id = blobs[rng.below(blobs.len())];
            plant(&work, actual, id)?;
            let path = loose_path(actual, id);
            fs::remove_file(&path)?;
            fs::write(&path, b"not a compressed object")?;
            damaged = Some(path);
        }
    }
    let url = actual.to_str().ok_or("non-UTF8 path")?;
    let mut push = vec!["push", url];
    push.extend(specs.iter().map(String::as_str));
    if let Some(path) = damaged {
        // A push that relies on the damaged copy must be refused. One that
        // sends its own copy may succeed. Removing the damaged file then
        // shows which happened: the strict check below fails unless a
        // valid copy arrived.
        let before = refs(actual, &[])?;
        let first = rgit_subprocess(&work, &push)?;
        if !first.status.success() {
            assert_eq!(refs(actual, &[])?, before, "seed {seed}");
        }
        fs::remove_file(path)?;
    }
    let pushed = rgit_subprocess(&work, &push)?;
    assert!(
        pushed.status.success(),
        "seed {seed} {format}: {}",
        String::from_utf8_lossy(&pushed.stderr)
    );
    push[1] = oracle.to_str().ok_or("non-UTF8 path")?;
    push.insert(1, "-q");
    git(&work, &push)?;
    assert_eq!(refs(actual, &[])?, refs(oracle, &[])?, "seed {seed}");
    assert_eq!(closure(actual)?, closure(oracle)?, "seed {seed}");
    git(actual, &["fsck", "--strict"])?;

    let [reader, twin] = &readers;
    if hazard >= 2 && !fresh.is_empty() {
        for _ in 0..rng.below(3) {
            plant(&work, reader, fresh[rng.below(fresh.len())])?;
        }
    }
    let fetched = rgit_subprocess(reader, &["fetch", "origin"])?;
    assert!(
        fetched.status.success(),
        "seed {seed} {format}: {}",
        String::from_utf8_lossy(&fetched.stderr)
    );
    git(twin, &["fetch", "-q", "origin"])?;
    let scope = ["refs/remotes", "refs/tags"];
    assert_eq!(refs(reader, &scope)?, refs(twin, &scope)?, "seed {seed}");
    assert_eq!(closure(reader)?, closure(twin)?, "seed {seed}");
    git(reader, &["fsck", "--strict"])?;
    Ok(())
}

// Set RGIT_MBT_RUNS for a wider sweep.
#[test]
fn seeded_incremental_transfers_match_git_and_never_trust_damaged_copies() -> Result {
    let runs = std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|runs| runs.parse().ok())
        .unwrap_or(6u64);
    for seed in 0..runs {
        let format = if seed % 2 == 0 { "sha1" } else { "sha256" };
        seeded_transfer(0x919_0000 + seed, format)?;
    }
    Ok(())
}

// A tag behind `history` commits, each also named by its own packed tag.
// The increment forks from the newest tag.
fn tagged_history(root: &Path, format: &str, history: usize) -> Result<String> {
    let base = snapshot_fixture(root, format, 64)?;
    for i in 0..history {
        fs::write(
            root.join(format!("cold/0/{}", i % 8)),
            format!("warm {i}\n"),
        )?;
        git(root, &["commit", "-qam", "release work"])?;
        git(root, &["tag", &format!("step-{i}")])?;
    }
    git(root, &["tag", "release"])?;
    fs::write(root.join("hot/file"), "two\n")?;
    git(root, &["commit", "-qam", "next"])?;
    Ok(base)
}

fn tagged_receiver(root: &Path, remote: &Path, format: &str, base: &str) -> Result<String> {
    let url = bare(remote, format)?;
    let main = format!("{base}:refs/heads/main");
    git(
        root,
        &["push", "-q", &url, &main, "refs/tags/*:refs/tags/*"],
    )?;
    git(remote, &["pack-refs", "--all"])?;
    git(remote, &["repack", "-adq"])?;
    Ok(url)
}

// Probes at n, 2n and 4n. Validation follows the pushed commits. It is
// independent of the history and refs behind a pinned tag. Without the
// pin it reads that history once: linear, with no second factor.
#[test]
fn incremental_push_validation_scales_with_the_increment() -> Result {
    let mut pushed = Vec::new();
    for commits in [4, 8, 16] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("work");
        snapshot_fixture(&root, "sha1", 256)?;
        let remote = tmp.path().join("remote");
        let url = bare(&remote, "sha1")?;
        git(&root, &["push", "-q", &url, "main"])?;
        git(&remote, &["repack", "-adq"])?;
        for i in 0..commits {
            fs::write(root.join("hot/file"), format!("edit {i}\n"))?;
            git(&root, &["commit", "-qam", "edit"])?;
        }
        let counters = validated(&root, &["push", &url, "main"]);
        eprintln!("{commits} commits: {counters:?}");
        // A commit, its root, the changed directory and the blob.
        assert!(counters.rows <= 4 * commits + 4, "{counters:?}");
        assert!(counters.aligned_trees <= 2 * commits, "{counters:?}");
        assert!(counters.existing_reads <= 3, "{counters:?}");
        assert_eq!(counters.existing_blob_checks, 0, "{counters:?}");
        git(&remote, &["fsck", "--strict", "--no-dangling"])?;
        pushed.push(counters);
    }
    assert!(pushed[2].rows > pushed[0].rows, "{pushed:?}");

    let mut pinned = Vec::new();
    let mut contested = Vec::new();
    for history in [8, 16, 32] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("work");
        let base = tagged_history(&root, "sha1", history)?;
        let remote = tmp.path().join("pinned");
        let url = tagged_receiver(&root, &remote, "sha1", &base)?;
        pinned.push(validated(&root, &["push", &url, "main"]));
        git(&remote, &["fsck", "--strict", "--no-dangling"])?;

        let remote = tmp.path().join("contested");
        let url = tagged_receiver(&root, &remote, "sha1", &base)?;
        fs::create_dir_all(remote.join("refs/tags"))?;
        for name in ["release".to_owned(), format!("step-{}", history - 1)] {
            fs::write(remote.join(format!("refs/tags/{name}.lock")), "")?;
        }
        let counters = validated(&root, &["push", &url, "main"]);
        eprintln!("{history} unpinned commits: {counters:?}");
        // Per commit: itself, its root and two changed directories, each
        // compared once with the protected branch tip.
        assert!(counters.existing_reads <= 4 * history + 8, "{counters:?}");
        assert!(counters.aligned_trees <= 3 * history + 8, "{counters:?}");
        assert!(counters.existing_blob_checks <= history, "{counters:?}");
        assert!(counters.rows <= 12 * history + 80, "{counters:?}");
        contested.push(counters);
    }
    assert!(
        pinned.windows(2).all(|pair| pair[0] == pair[1]),
        "{pinned:?}"
    );
    assert_eq!(pinned[0].existing_blob_checks, 0, "{pinned:?}");
    assert!(pinned[0].existing_reads <= 3, "{pinned:?}");
    assert!(contested[2].existing_reads > contested[0].existing_reads);
    Ok(())
}

// Interrupt a push that pins a packed tag at each publication cut, both
// by returning an injected error and by aborting the process. A fresh
// process must see the old refs, a strict receiver, an untouched foreign
// lock and, after an error, neither a leftover pin nor a private pack.
#[cfg(debug_assertions)]
#[test]
fn pinned_tag_push_cuts_keep_refs_and_release_the_pin() -> Result {
    use crate::lifecycle_support::crash::{expect_abort, expect_injected, with_failpoint};
    fn files(dir: &Path, found: &mut Vec<std::path::PathBuf>) -> Result {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                files(&entry.path(), found)?;
            } else {
                found.push(entry.path());
            }
        }
        found.sort_unstable();
        Ok(())
    }
    for (format, annotated) in [("sha1", false), ("sha256", true)] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("work");
        let base = snapshot_fixture(&root, format, 16)?;
        fs::write(root.join("cold/0/1"), "warm\n")?;
        git(&root, &["commit", "-qam", "release work"])?;
        if annotated {
            git(&root, &["tag", "-am", "release", "release"])?;
        } else {
            git(&root, &["tag", "release"])?;
        }
        fs::write(root.join("hot/file"), "two\n")?;
        git(&root, &["commit", "-qam", "next"])?;
        let tip = text(git(&root, &["rev-parse", "HEAD"])?)?;
        let mut case = 0;
        for (point, published) in [
            ("transport.pack-validated", false),
            ("transport.pack-before-index", false),
            ("transport.push-before-refs", true),
            ("transport.refs-locked", false),
        ] {
            for injected in [true, false] {
                case += 1;
                let remote = tmp.path().join(format!("remote-{case}"));
                let url = tagged_receiver(&root, &remote, format, &base)?;
                let foreign = remote.join("refs/tags/foreign.lock");
                fs::create_dir_all(remote.join("refs/tags"))?;
                fs::write(&foreign, b"foreign")?;
                let before = refs(&remote, &[])?;
                let mut stored = Vec::new();
                files(&remote.join("objects"), &mut stored)?;
                let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
                command
                    .arg("-C")
                    .arg(&root)
                    .args(["push", &url, "main"])
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", root.join("no-config"));
                let spec = if injected {
                    format!("{point}:error")
                } else {
                    point.to_owned()
                };
                with_failpoint(&mut command, &spec);
                let output = command.output()?;
                if injected {
                    expect_injected(&output, point)?;
                } else {
                    expect_abort(&output, point)?;
                }
                let context = format!("{format} {spec}");
                assert_eq!(refs(&remote, &[])?, before, "{context}");
                assert_eq!(fs::read(&foreign)?, b"foreign", "{context}");
                git(&remote, &["fsck", "--strict", "--no-dangling"])?;
                let mut left = Vec::new();
                files(&remote, &mut left)?;
                let locks: Vec<_> = left
                    .iter()
                    .filter(|path| path.extension().is_some_and(|ext| ext == "lock"))
                    .filter(|path| **path != foreign)
                    .collect();
                if injected {
                    // Destructors ran: the pin and every ref lock are gone.
                    assert!(locks.is_empty(), "{context} {locks:?}");
                    let mut now = Vec::new();
                    files(&remote.join("objects"), &mut now)?;
                    if published {
                        assert!(now.len() > stored.len(), "{context}");
                        assert!(stored.iter().all(|path| now.contains(path)), "{context}");
                    } else {
                        assert_eq!(now, stored, "{context}");
                    }
                } else {
                    for lock in locks {
                        fs::remove_file(lock)?;
                    }
                }
                run(&root, &["push", &url, "main"]);
                assert_eq!(
                    text(git(&remote, &["rev-parse", "main"])?)?,
                    tip,
                    "{context}"
                );
                assert_eq!(
                    git(&remote, &["rev-parse", "release"])?.stdout,
                    git(&root, &["rev-parse", "release"])?.stdout
                );
                assert_eq!(fs::read(&foreign)?, b"foreign", "{context}");
                git(&remote, &["fsck", "--strict", "--no-dangling"])?;
            }
        }
    }
    Ok(())
}
