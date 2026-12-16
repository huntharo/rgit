//! Independent C Git fixtures for index v4, reachability bitmaps and rerere.
#![forbid(unsafe_code)]

#[cfg(debug_assertions)]
#[allow(unused_imports)]
use crate::lifecycle_support;
#[allow(unused_imports)]
use crate::support;
#[allow(unused_imports)]
use crate::wave6_support;

use std::{fs, path::Path};

use support::{Result, git};
use wave6_support::{Driver, command, init, run, success};

const FORMATS: [(&str, &str); 4] = [
    ("sha1", "files"),
    ("sha1", "reftable"),
    ("sha256", "files"),
    ("sha256", "reftable"),
];

fn rgit(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    success(Driver::Rgit, root, args, b"")
}

fn conflict(driver: Driver, root: &Path) -> Result {
    let result = run(driver, root, &["merge", "other"], b"")?;
    assert_eq!(result.status.code(), Some(1), "{driver:?}: {result:?}");
    Ok(())
}

#[test]
fn index_v4_cross_reads_long_paths_flags_and_conflict_stages() -> Result {
    for (hash, backend) in FORMATS {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        if !init(root, hash, backend)? {
            continue;
        }
        let dir = format!("{}{}", "a".repeat(140), "/shared");
        fs::create_dir_all(root.join(&dir))?;
        for file in ["first", "second", "intent"] {
            fs::write(root.join(&dir).join(file), b"nested\n")?;
        }
        let first = format!("{dir}/first");
        let second = format!("{dir}/second");
        let intent = format!("{dir}/intent");
        git(root, &["add", &first, &second])?;
        git(root, &["add", "-N", &intent])?;
        git(root, &["update-index", "--skip-worktree", &first])?;
        git(root, &["update-index", "--assume-unchanged", &second])?;
        let id = String::from_utf8(git(root, &["rev-parse", "HEAD:tracked"])?.stdout)?;
        let remove = "0".repeat(id.trim_end().len());
        let stages = format!(
            "0 {remove}\ttracked\n100644 {} 2\ttracked\n100644 {} 3\ttracked\n",
            id.trim_end(),
            id.trim_end()
        );
        success(
            Driver::Git,
            root,
            &["update-index", "--index-info"],
            stages.as_bytes(),
        )?;

        git(
            root,
            &[
                "-c",
                "index.threads=2",
                "-c",
                "index.recordEndOfIndexEntries=true",
                "update-index",
                "--index-version",
                "4",
            ],
        )?;
        let original = fs::read(root.join(".git/index"))?;
        assert_eq!(&original[..8], b"DIRC\0\0\0\x04");
        let expected = git(root, &["ls-files", "--stage", "-z"])?.stdout;
        let flags = git(root, &["ls-files", "-v", "-z"])?.stdout;
        let status = git(
            root,
            &["--no-optional-locks", "status", "--porcelain=v1", "-z"],
        )?
        .stdout;
        assert_eq!(rgit(root, &["ls-files", "--stage", "-z"])?, expected);
        for version in ["3", "4"] {
            rgit(root, &["update-index", "--index-version", version])?;
            let written = fs::read(root.join(".git/index"))?;
            assert_eq!(written[7], version.parse::<u8>()?);
            if version == "4" {
                assert!(written.windows(4).any(|window| window == b"IEOT"));
                assert!(written.windows(4).any(|window| window == b"EOIE"));
                let end = written
                    .windows(4)
                    .position(|window| window == b"IEOT")
                    .ok_or("IEOT")?;
                let width = if hash == "sha1" { 20 } else { 32 };
                let original_end = original
                    .windows(4)
                    .position(|window| window == b"IEOT" || window == b"EOIE" || window == b"TREE")
                    .unwrap_or(original.len() - width);
                assert_eq!(
                    &written[..end],
                    &original[..original_end],
                    "{hash}/{backend}"
                );
            }
            assert_eq!(git(root, &["ls-files", "--stage", "-z"])?.stdout, expected);
            assert_eq!(git(root, &["ls-files", "-v", "-z"])?.stdout, flags);
            assert_eq!(
                git(
                    root,
                    &["--no-optional-locks", "status", "--porcelain=v1", "-z"]
                )?
                .stdout,
                status
            );
            git(root, &["fsck", "--strict"])?;
        }
        git(root, &["config", "index.version", "4"])?;
        git(root, &["update-index", "--index-version", "3"])?;
        fs::write(root.join("extra"), b"added\n")?;
        rgit(root, &["add", "extra"])?;
        assert_eq!(fs::read(root.join(".git/index"))?[7], 4);
    }
    Ok(())
}

fn bitmap_repo(root: &Path, hash: &str) -> Result {
    init(root, hash, "files")?;
    git(root, &["branch", "base"])?;
    for content in [b"new\n".as_slice(), b"latest\n"] {
        fs::write(root.join("tracked"), content)?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "change"])?;
    }
    git(root, &["tag", "-am", "annotated", "tip"])?;
    Ok(())
}

#[test]
fn pack_and_midx_bitmaps_cross_read_both_hashes() -> Result {
    for hash in ["sha1", "sha256"] {
        for midx in [false, true] {
            for writer in [Driver::Git, Driver::Rgit] {
                let tmp = tempfile::tempdir()?;
                let root = tmp.path();
                bitmap_repo(root, hash)?;
                let mut args = vec!["repack", "-a", "-d", "-b"];
                if midx {
                    args.push("--write-midx");
                }
                let mut write = command(writer, root);
                if matches!(writer, Driver::Git) {
                    write.args(["-c", "pack.writeBitmapLookupTable=true"]);
                }
                let result = write.args(&args).output()?;
                assert!(
                    result.status.success(),
                    "{writer:?} {hash} {midx}: {result:?}"
                );
                git(root, &["rev-list", "--test-bitmap", "HEAD"])?;
                for roots in [vec!["--all"], vec!["HEAD"], vec!["base..HEAD"]] {
                    let mut count = vec!["rev-list", "--count", "--objects", "--use-bitmap-index"];
                    count.extend(roots);
                    let expected = git(root, &count)?.stdout;
                    assert_eq!(
                        rgit(root, &count)?,
                        expected,
                        "{writer:?} {hash} {midx} {count:?}"
                    );
                    count[3] = "--no-use-bitmap-index";
                    assert_eq!(
                        rgit(root, &count)?,
                        expected,
                        "{writer:?} {hash} {midx} {count:?}"
                    );
                }
                git(root, &["fsck", "--strict"])?;
                // Corrupt a sidecar so a silently unused bitmap fails the oracle.
                let pack = root.join(".git/objects/pack");
                let path = fs::read_dir(&pack)?
                    .filter_map(|f| f.ok().map(|f| f.path()))
                    .find(|name| {
                        name.extension()
                            .is_some_and(|extension| extension == "bitmap")
                    })
                    .ok_or("bitmap sidecar")?;
                let mut bytes = fs::read(&path)?;
                bytes[8] ^= 0x80;
                #[cfg(windows)]
                {
                    let mut permissions = fs::metadata(&path)?.permissions();
                    #[expect(
                        clippy::permissions_set_readonly_false,
                        reason = "Windows read-only attribute"
                    )]
                    permissions.set_readonly(false);
                    fs::set_permissions(&path, permissions)?;
                }
                fs::remove_file(&path)?;
                fs::write(&path, bytes)?;
                let rejected = run(
                    Driver::Rgit,
                    root,
                    &["rev-list", "--count", "--objects", "HEAD"],
                    b"",
                )?;
                assert_eq!(
                    rejected.status.code(),
                    Some(128),
                    "{writer:?} {hash} {midx} {rejected:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn rerere_cache_and_tracking_round_trip_with_c_git() -> Result {
    for (hash, backend) in FORMATS {
        for (recorder, consumer) in [(Driver::Git, Driver::Rgit), (Driver::Rgit, Driver::Git)] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            if !init(root, hash, backend)? {
                continue;
            }
            git(root, &["config", "rerere.enabled", "true"])?;
            if matches!(recorder, Driver::Git) {
                git(root, &["config", "merge.conflictStyle", "diff3"])?;
            }
            git(root, &["switch", "-qc", "other"])?;
            fs::write(root.join("tracked"), b"theirs\n")?;
            git(root, &["commit", "-qam", "theirs"])?;
            git(root, &["switch", "-q", "main"])?;
            fs::write(root.join("tracked"), b"ours\n")?;
            git(root, &["commit", "-qam", "ours"])?;
            conflict(recorder, root)?;
            let mark = root.join(".git/MERGE_RR");
            let first = fs::read(&mark)?;
            assert!(first.ends_with(b"\ttracked\0"));
            assert_eq!(rgit(root, &["rerere", "status"])?, b"tracked\n");
            assert_eq!(rgit(root, &["rerere", "remaining"])?, b"tracked\n");
            let diff = rgit(root, &["rerere", "diff"])?;
            assert!(diff.starts_with(b"--- a/tracked\n+++ b/tracked\n"));
            fs::write(root.join("tracked"), b"resolved\n")?;
            success(recorder, root, &["rerere"], b"")?;
            assert!(fs::read(&mark)?.is_empty());
            success(recorder, root, &["merge", "--abort"], b"")?;
            git(root, &["config", "--unset", "rerere.enabled"])?;
            conflict(consumer, root)?;
            assert_eq!(
                fs::read(root.join("tracked"))?,
                b"resolved\n",
                "{hash}/{backend} {recorder:?} -> {consumer:?}"
            );
            assert_eq!(rgit(root, &["rerere", "remaining"])?, b"");
            assert_eq!(
                git(root, &["ls-files", "-u"])?
                    .stdout
                    .split(|&b| b == b'\n')
                    .count(),
                4
            );
            rgit(root, &["rerere", "forget", "tracked"])?;
            assert_eq!(fs::read(&mark)?, first);
            rgit(root, &["rerere", "clear"])?;
            assert!(fs::read(&mark)?.is_empty());
            rgit(root, &["rerere", "gc"])?;
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn repack_refreshes_a_loose_snapshot_after_another_git_packs_it() -> Result {
    use lifecycle_support::crash::Paused;

    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    bitmap_repo(root, "sha1")?;
    let mut repack = command(Driver::Rgit, root);
    repack.args(["repack", "-a", "-d"]);
    let process = Paused::spawn(&mut repack, "maintenance.before-loose-validation")?;
    git(root, &["repack", "-a", "-d"])?;
    let result = process.release()?;
    assert!(result.status.success(), "{result:?}");
    git(root, &["fsck", "--strict"])?;
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn bitmap_publication_failure_keeps_pack_readable_and_allows_retry() -> Result {
    use lifecycle_support::crash::{expect_abort, expect_injected};

    for (midx, abort) in [(false, false), (false, true), (true, false), (true, true)] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        bitmap_repo(root, "sha256")?;
        let mut args = vec!["repack", "-a", "-d", "--write-bitmap-index"];
        if midx {
            args.push("--write-midx");
        }
        let point = "maintenance.before-bitmap";
        let mode = if abort { "abort" } else { "error" };
        let result = command(Driver::Rgit, root)
            .args(&args)
            .env("RGIT_FAILPOINT", format!("{point}:{mode}"))
            .output()?;
        if abort {
            expect_abort(&result, point)?;
        } else {
            expect_injected(&result, point)?;
        }
        git(root, &["fsck", "--strict"])?;
        let objects = root.join(".git/objects");
        let pack = objects.join("pack");
        let files = fs::read_dir(&pack)?.collect::<std::io::Result<Vec<_>>>()?;
        assert!(
            files
                .iter()
                .all(|entry| entry.path().extension().is_none_or(|ext| ext != "bitmap"))
        );
        let locks = files
            .iter()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "lock"))
            .collect::<Vec<_>>();
        assert_eq!(locks.len(), if abort { 1 + usize::from(midx) } else { 0 });
        if abort {
            // The only concurrent process in this fixture has exited. Remove
            // the stale locks that this interrupted invocation created.
            assert!(!objects.join("rgit-maintenance.lock").exists());
            for lock in locks {
                assert!(
                    lock.ends_with("multi-pack-index.lock")
                        || lock
                            .with_extension("")
                            .extension()
                            .is_some_and(|ext| ext == "bitmap")
                );
                fs::remove_file(lock)?;
            }
        }
        rgit(root, &args)?;
        git(root, &["rev-list", "--test-bitmap", "HEAD"])?;
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn rerere_postimage_publication_resumes_after_interruption() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root, "sha1", "files")?;
    git(root, &["config", "rerere.enabled", "true"])?;
    git(root, &["switch", "-qc", "other"])?;
    fs::write(root.join("tracked"), b"theirs\n")?;
    git(root, &["commit", "-qam", "theirs"])?;
    git(root, &["switch", "-q", "main"])?;
    fs::write(root.join("tracked"), b"ours\n")?;
    git(root, &["commit", "-qam", "ours"])?;
    conflict(Driver::Rgit, root)?;
    let track = fs::read(root.join(".git/MERGE_RR"))?;
    fs::write(root.join("tracked"), b"resolution\n")?;
    for mode in ["error", "abort"] {
        let point = "rerere.before-image";
        let failed = command(Driver::Rgit, root)
            .args(["rerere"])
            .env("RGIT_FAILPOINT", format!("{point}:{mode}"))
            .output()?;
        if mode == "abort" {
            lifecycle_support::crash::expect_abort(&failed, point)?;
        } else {
            lifecycle_support::crash::expect_injected(&failed, point)?;
        }
        assert_eq!(fs::read(root.join(".git/MERGE_RR"))?, track);
        assert_eq!(fs::read(root.join("tracked"))?, b"resolution\n");
        git(root, &["fsck", "--strict"])?;
    }
    let hex = track
        .split(|&byte| byte == b'\t')
        .next()
        .ok_or("conflict id")?;
    let cache = root.join(".git/rr-cache").join(std::str::from_utf8(hex)?);
    assert!(!cache.join("postimage").exists());
    fs::remove_file(cache.join("postimage.lock"))?;
    fs::remove_file(root.join(".git/MERGE_RR.lock"))?;
    fs::remove_file(root.join(".git/rr-cache.lock"))?;
    let point = "rerere.before-tracking";
    let failed = command(Driver::Rgit, root)
        .args(["rerere"])
        .env("RGIT_FAILPOINT", format!("{point}:error"))
        .output()?;
    lifecycle_support::crash::expect_injected(&failed, point)?;
    assert_eq!(fs::read(root.join(".git/MERGE_RR"))?, track);
    assert_eq!(fs::read(cache.join("postimage"))?, b"resolution\n");
    rgit(root, &["rerere"])?;
    rgit(root, &["merge", "--abort"])?;
    conflict(Driver::Git, root)?;
    assert_eq!(fs::read(root.join("tracked"))?, b"resolution\n");
    Ok(())
}

#[test]
fn midx_bitmap_uses_pseudo_pack_order_across_physical_packs() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root, hash, "files")?;
        git(root, &["repack", "-a", "-d"])?;
        fs::write(root.join("tracked"), b"new\n")?;
        git(root, &["commit", "-qam", "new"])?;
        git(root, &["repack", "-d"])?;
        let packs = fs::read_dir(root.join(".git/objects/pack"))?
            .filter(|entry| {
                entry
                    .as_ref()
                    .is_ok_and(|entry| entry.path().extension().is_some_and(|ext| ext == "pack"))
            })
            .count();
        assert!(packs >= 2, "{hash} has {packs} physical packs");
        git(
            root,
            &[
                "-c",
                "pack.writeBitmapLookupTable=true",
                "multi-pack-index",
                "write",
                "--bitmap",
            ],
        )?;
        let args = [
            "rev-list",
            "--count",
            "--objects",
            "--use-bitmap-index",
            "--all",
        ];
        assert_eq!(rgit(root, &args)?, git(root, &args)?.stdout);
        git(root, &["rev-list", "--test-bitmap", "HEAD"])?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_rerere_records_live_and_final_unmapped_resolution() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for (hash, backend) in FORMATS {
        for phase in ["live", "final-unmap"] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            if !init(root, hash, backend)? {
                continue;
            }
            git(root, &["mv", "tracked", "mapped"])?;
            git(root, &["commit", "-qm", "rename for mmap gate"])?;
            git(root, &["config", "rerere.enabled", "true"])?;
            git(root, &["switch", "-qc", "other"])?;
            fs::write(root.join("mapped"), b"theirs\n")?;
            git(root, &["commit", "-qam", "theirs"])?;
            git(root, &["switch", "-q", "main"])?;
            fs::write(root.join("mapped"), b"ours\n")?;
            git(root, &["commit", "-qam", "ours"])?;
            conflict(Driver::Rgit, root)?;
            let expected = fs::read(root.join("mapped"))?
                .into_iter()
                .map(|b| b ^ 1)
                .collect::<Vec<_>>();
            let result = std::process::Command::new("python3")
                .arg(&helper)
                .arg(root)
                .arg(phase)
                .arg("::command::")
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(root)
                .arg("rerere")
                .output()?;
            assert!(result.status.success(), "{result:?}");
            let output = std::str::from_utf8(&result.stdout)?;
            if output.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                eprintln!("{output}");
                continue;
            }
            assert!(
                output.contains("STATUS PASS APFS") && output.contains("RESULT 0 "),
                "{output}"
            );
            rgit(root, &["merge", "--abort"])?;
            conflict(Driver::Git, root)?;
            assert_eq!(
                fs::read(root.join("mapped"))?,
                expected,
                "{hash}/{backend}/{phase}"
            );
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[test]
fn native_apfs_rerere_records_live_and_final_unmapped_resolution() {
    eprintln!("SKIP native APFS rerere requires macOS");
}

#[test]
fn rerere_reuses_in_cherry_pick_rebase_and_revert() -> Result {
    for (hash, backend) in FORMATS {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        if !init(root, hash, backend)? {
            continue;
        }
        git(root, &["config", "rerere.enabled", "true"])?;
        git(root, &["branch", "base"])?;
        git(root, &["switch", "-qc", "other"])?;
        fs::write(root.join("tracked"), b"theirs\n")?;
        git(root, &["commit", "-qam", "theirs"])?;
        git(root, &["switch", "-q", "main"])?;
        fs::write(root.join("tracked"), b"ours\n")?;
        git(root, &["commit", "-qam", "ours"])?;
        conflict(Driver::Rgit, root)?;
        fs::write(root.join("tracked"), b"resolved\n")?;
        rgit(root, &["add", "tracked"])?;
        rgit(root, &["commit", "-qm", "resolved merge"])?;
        git(root, &["reset", "--hard", "HEAD^1"])?;
        for operation in ["cherry-pick", "rebase"] {
            let stopped = run(Driver::Rgit, root, &[operation, "other"], b"")?;
            assert_eq!(
                stopped.status.code(),
                Some(1),
                "{hash}/{backend}/{operation}: {stopped:?}"
            );
            assert_eq!(fs::read(root.join("tracked"))?, b"resolved\n");
            rgit(root, &[operation, "--abort"])?;
        }
        let stopped = run(Driver::Git, root, &["revert", "--no-edit", "other"], b"")?;
        assert_eq!(
            stopped.status.code(),
            Some(1),
            "{hash}/{backend}/revert: {stopped:?}"
        );
        fs::write(root.join("tracked"), b"reverted\n")?;
        git(root, &["rerere"])?;
        git(root, &["revert", "--abort"])?;
        let stopped = run(Driver::Rgit, root, &["revert", "other"], b"")?;
        assert_eq!(
            stopped.status.code(),
            Some(1),
            "{hash}/{backend}/revert: {stopped:?}"
        );
        assert_eq!(fs::read(root.join("tracked"))?, b"reverted\n");
        rgit(root, &["revert", "--abort"])?;
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_index_v4_and_bitmap_preserve_live_and_final_unmapped_changes() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for (hash, backend) in FORMATS {
        for phase in ["live", "final-unmap"] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            if !init(root, hash, backend)? {
                continue;
            }
            git(root, &["mv", "tracked", "mapped"])?;
            git(root, &["commit", "-qm", "rename for mmap gate"])?;
            let staged = git(root, &["ls-files", "--stage", "-z"])?.stdout;
            // Move the old index outside Git's timestamp-resolution window.
            // A version-only rewrite must carry the racy-clean guard forward
            // instead of relying on the replacement index landing quickly.
            fs::OpenOptions::new()
                .write(true)
                .open(root.join(".git/index"))?
                .set_times(
                    fs::FileTimes::new()
                        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1)),
                )?;
            let mut check = std::process::Command::new("python3");
            check.arg(&helper).arg(root).arg(phase);
            for args in [
                &["update-index", "--index-version", "4"][..],
                &["repack", "-a", "-d", "-b"][..],
            ] {
                check
                    .arg("::command::")
                    .arg(env!("CARGO_BIN_EXE_rgit"))
                    .arg("-C")
                    .arg(root)
                    .args(args);
            }
            let result = check.output()?;
            assert!(result.status.success(), "{result:?}");
            let output = std::str::from_utf8(&result.stdout)?;
            if output.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                eprintln!("{output}");
                continue;
            }
            assert!(output.contains("STATUS PASS APFS"), "{output}");
            assert_eq!(
                output
                    .lines()
                    .filter(|line| line.starts_with("RESULT 0 "))
                    .count(),
                2,
                "{output}"
            );
            assert_eq!(git(root, &["ls-files", "--stage", "-z"])?.stdout, staged);
            assert_eq!(
                git(root, &["status", "--porcelain"])?.stdout,
                b" M mapped\n"
            );
            assert_eq!(fs::read(root.join(".git/index"))?[7], 4);
            git(root, &["rev-list", "--test-bitmap", "HEAD"])?;
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[test]
fn native_apfs_index_v4_and_bitmap_preserve_live_and_final_unmapped_changes() {
    eprintln!("SKIP native APFS index and bitmap publication require macOS");
}

#[test]
fn rerere_forgets_reused_multi_hunk_resolution_after_context_changes() -> Result {
    fn contents(context: &str, first: &str, second: &str) -> Vec<u8> {
        let separator = "unchanged\n".repeat(10);
        format!("{context}\n{separator}{first}\n{separator}{second}\n{separator}").into_bytes()
    }

    for ((hash, backend), width) in FORMATS
        .into_iter()
        .flat_map(|format| [7, 13].map(|width| (format, width)))
    {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        if !init(root, hash, backend)? {
            continue;
        }
        let tracked = root.join("tracked");
        git(root, &["config", "rerere.enabled", "true"])?;
        fs::write(
            root.join(".gitattributes"),
            format!("tracked conflict-marker-size={width}\n"),
        )?;
        git(root, &["add", ".gitattributes"])?;
        fs::write(&tracked, contents("old context", "base one", "base two"))?;
        git(root, &["commit", "-qam", "base"])?;
        git(root, &["switch", "-qc", "other"])?;
        fs::write(&tracked, contents("old context", "their one", "their two"))?;
        git(root, &["commit", "-qam", "theirs"])?;
        git(root, &["switch", "-q", "main"])?;
        fs::write(&tracked, contents("old context", "our one", "our two"))?;
        git(root, &["commit", "-qam", "ours"])?;
        conflict(Driver::Git, root)?;
        let tracking = root.join(".git/MERGE_RR");
        let record = fs::read(&tracking)?;
        let id = record.split(|&byte| byte == b'\t').next().ok_or("id")?;
        let cache = root.join(".git/rr-cache").join(std::str::from_utf8(id)?);
        fs::write(
            &tracked,
            contents("old context", "resolved one", "resolved two"),
        )?;
        git(root, &["rerere"])?;
        git(root, &["merge", "--abort"])?;
        fs::write(&tracked, contents("new context", "our one", "our two"))?;
        git(root, &["commit", "-qam", "change context"])?;
        conflict(Driver::Git, root)?;
        let resolution = contents("new context", "resolved one", "resolved two");
        assert_eq!(fs::read(&tracked)?, resolution);
        let old_preimage = fs::read(cache.join("preimage"))?;
        let postimage = fs::read(cache.join("postimage"))?;

        git(root, &["rerere", "forget", "tracked"])?;
        let expected = fs::read(&tracking)?;
        let new_preimage = fs::read(cache.join("preimage"))?;
        assert_eq!(expected, record);
        assert_ne!(old_preimage, new_preimage);
        assert!(!cache.join("postimage").exists());
        fs::write(cache.join("preimage"), old_preimage)?;
        fs::write(cache.join("postimage"), postimage)?;
        fs::write(&tracking, b"")?;

        rgit(root, &["rerere", "forget", "tracked"])?;
        assert_eq!(
            fs::read(&tracking)?,
            expected,
            "{hash}/{backend} width {width}"
        );
        assert_eq!(fs::read(cache.join("preimage"))?, new_preimage);
        assert!(!cache.join("postimage").exists());
        assert_eq!(fs::read(&tracked)?, resolution);
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn rerere_forget_retains_reusable_resolution_until_tracking_is_published() -> Result {
    for (hash, backend) in FORMATS {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        if !init(root, hash, backend)? {
            continue;
        }
        git(root, &["config", "rerere.enabled", "true"])?;
        git(root, &["switch", "-qc", "other"])?;
        fs::write(root.join("tracked"), b"theirs\n")?;
        git(root, &["commit", "-qam", "theirs"])?;
        git(root, &["switch", "-q", "main"])?;
        fs::write(root.join("tracked"), b"ours\n")?;
        git(root, &["commit", "-qam", "ours"])?;
        conflict(Driver::Git, root)?;
        let tracking = root.join(".git/MERGE_RR");
        let record = fs::read(&tracking)?;
        let id = record.split(|&byte| byte == b'\t').next().ok_or("id")?;
        let cache = root.join(".git/rr-cache").join(std::str::from_utf8(id)?);
        fs::write(root.join("tracked"), b"resolution\n")?;
        git(root, &["rerere"])?;
        git(root, &["merge", "--abort"])?;
        conflict(Driver::Git, root)?;
        assert!(fs::read(&tracking)?.is_empty());
        assert_eq!(fs::read(cache.join("postimage"))?, b"resolution\n");

        let point = "rerere.before-tracking";
        let failed = command(Driver::Rgit, root)
            .args(["rerere", "forget", "tracked"])
            .env("RGIT_FAILPOINT", point)
            .output()?;
        lifecycle_support::crash::expect_abort(&failed, point)?;
        assert!(fs::read(&tracking)?.is_empty());
        assert_eq!(
            fs::read(cache.join("postimage")).ok().as_deref(),
            Some(b"resolution\n".as_slice()),
            "{hash}/{backend}"
        );
        git(root, &["fsck", "--strict"])?;

        // A fresh writer preserves the exited process's locks.
        let locked = run(Driver::Rgit, root, &["rerere", "forget", "tracked"], b"")?;
        assert_eq!(locked.status.code(), Some(128), "{locked:?}");
        for name in ["MERGE_RR.lock", "rr-cache.lock"] {
            fs::remove_file(root.join(".git").join(name))?;
        }
        rgit(root, &["rerere", "forget", "tracked"])?;
        assert_eq!(fs::read(&tracking)?, record);
        assert!(!cache.join("postimage").exists());
        assert_eq!(git(root, &["rerere", "status"])?.stdout, b"tracked\n");
    }
    Ok(())
}
