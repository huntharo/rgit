//! PWR-628. Independent C Git packs and sparse, over-limit files.
use crate::support::{Result, fixture, git, rgit, same};
use std::{
    fs,
    path::{Path, PathBuf},
};

fn packed(hash: &str) -> Result<tempfile::TempDir> {
    let dir = fixture(hash)?;
    git(dir.path(), &["repack", "-adq"])?;
    Ok(dir)
}

fn index(root: &Path) -> Result<PathBuf> {
    for entry in fs::read_dir(root.join(".git/objects/pack"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "idx") {
            return Ok(path);
        }
    }
    Err("missing pack index".into())
}

fn head(root: &Path) -> Result<String> {
    Ok(
        String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
            .trim()
            .to_owned(),
    )
}

fn corrupt(path: &Path) -> Result {
    let mut bytes = fs::read(path)?;
    *bytes.last_mut().ok_or("empty fixture")? ^= 1;
    fs::rename(path, path.with_extension("saved"))?;
    fs::write(path, bytes)?;
    Ok(())
}

fn rejected(root: &Path, args: &[&str], message: &str) -> Result {
    let out = rgit(root, args)?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(128), "{args:?} {stderr}");
    assert!(stderr.contains(message), "{args:?} {stderr}");
    assert!(out.stdout.is_empty());
    Ok(())
}

#[test]
fn loose_copy_precedes_pack_and_midx() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = packed(hash)?;
        let root = dir.path();
        git(root, &["multi-pack-index", "write"])?;
        let id = head(root)?;
        let shard = root.join(".git/objects").join(&id[..2]);
        fs::create_dir_all(&shard)?;
        let loose = shard.join(&id[2..]);
        fs::write(&loose, b"invalid loose copy")?;
        rejected(root, &["cat-file", "-p", &id], "fatal:")?;
        fs::remove_file(loose)?;
        same(root, &["cat-file", "-p", &id])?;
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn absent_shards_add_no_opens_per_commit() -> Result {
    let dir = fixture("sha1")?;
    let root = dir.path();
    let mut baseline = None;
    for count in 1..=8 {
        if count > 1 {
            git(root, &["commit", "-qm", "next", "--allow-empty"])?;
        }
        if ![1, 2, 4, 8].contains(&count) {
            continue;
        }
        git(root, &["repack", "-adq"])?;
        for entry in fs::read_dir(root.join(".git/objects"))? {
            let entry = entry?;
            if entry.file_name().len() == 2 {
                fs::remove_dir(entry.path())?;
            }
        }
        let opens = |args: &[&str]| -> Result<usize> {
            let out = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
                .current_dir(root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", root.join("no-global"))
                .env("RGIT_TEST_COUNT_IO", "1")
                .args(args)
                .output()?;
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            if args[0] == "rev-list" {
                assert_eq!(out.stdout, format!("{count}\n").as_bytes());
            } else {
                assert!(String::from_utf8_lossy(&out.stdout).contains("refs/tags/tip"));
            }
            Ok(std::str::from_utf8(&out.stderr)?
                .lines()
                .filter(|s| *s == "rgit-test-io open_read 1")
                .count())
        };
        // ls-remote peels tags through ReadSession directly. rev-list
        // uses the separate InspectionObjects fanout snapshot.
        git(root, &["tag", "-f", "tip"])?;
        let history = &["rev-list", "--count", "HEAD"];
        let tags = &["ls-remote", "."];
        let absent = opens(history)?;
        let tag_opens = opens(tags)?;
        assert!(absent > 0);
        assert_eq!(absent, *baseline.get_or_insert(absent));
        // Positive control. An existing shard must be probed even if empty.
        let shard = root.join(".git/objects").join(&head(root)?[..2]);
        fs::create_dir(&shard)?;
        assert!(opens(history)? > absent);
        assert!(opens(tags)? > tag_opens);
    }
    Ok(())
}

#[test]
fn midx_hit_only_loads_the_selected_index() -> Result {
    let dir = packed("sha1")?;
    let root = dir.path();
    let first = index(root)?;
    let old = head(root)?;
    git(root, &["commit", "-qm", "second", "--allow-empty"])?;
    git(root, &["repack", "-dq"])?;
    git(root, &["multi-pack-index", "write"])?;
    let new = head(root)?;
    let expected = git(root, &["cat-file", "-p", &new])?.stdout;
    corrupt(&first)?;
    let out = rgit(root, &["cat-file", "-p", &new])?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, expected);
    rejected(root, &["cat-file", "-p", &old], "checksum")
}

#[test]
fn corrupted_pack_index_and_midx_are_fatal() -> Result {
    for hash in ["sha1", "sha256"] {
        for ext in ["idx", "pack", "midx"] {
            let dir = packed(hash)?;
            let root = dir.path();
            git(root, &["multi-pack-index", "write"])?;
            let path = if ext == "midx" {
                root.join(".git/objects/pack/multi-pack-index")
            } else {
                index(root)?.with_extension(ext)
            };
            corrupt(&path)?;
            rejected(root, &["rev-list", "--count", "HEAD"], "checksum")?;
        }
    }
    Ok(())
}

#[test]
fn index_limits_reject_sparse_oversize_inputs() -> Result {
    // Full in-memory index ceiling (2^24 SHA-256 objects + 1 MiB) vs the
    // bounded positional reader ceiling (32 GiB for `PointIndex` / `PointMidx`).
    const FULL_INDEX_LIMIT: u64 = (1 << 24) * (32 + 8 + 8 + 4) + (1 << 20);
    #[cfg(unix)]
    const POSITIONAL_INDEX_LIMIT: u64 = 32_u64 << 30;
    let args = &["rev-list", "--count", "HEAD"];
    for midx in [true, false] {
        let dir = packed("sha1")?;
        let root = dir.path();
        let path = if midx {
            root.join(".git/objects/pack/multi-pack-index")
        } else {
            index(root)?
        };
        if path.exists() {
            fs::rename(&path, path.with_extension("saved"))?;
        }
        let file = fs::File::create(path)?;
        // Above the old 512 MiB and 833 MiB full-index limits, positional
        // readers still validate headers cleanly without materializing sparse
        // extents, up to the 32 GiB positional ceiling.
        let invalid_header = if midx {
            "malformed multi-pack-index header"
        } else {
            "pack index format other than v2"
        };
        for len in [(512 << 20) + 1, FULL_INDEX_LIMIT, FULL_INDEX_LIMIT + 1] {
            file.set_len(len)?;
            rejected(root, args, invalid_header)?;
        }
        // Full in-memory verification still enforces the 833 MiB full-index cap.
        let fsck = rgit(root, &["fsck", "--strict"])?;
        let fsck_stderr = String::from_utf8_lossy(&fsck.stderr);
        assert!(!fsck.status.success(), "fsck unexpectedly succeeded");
        assert!(
            fsck_stderr.contains("repository file size"),
            "fsck stderr: {fsck_stderr}"
        );
        #[cfg(unix)]
        {
            file.set_len(POSITIONAL_INDEX_LIMIT)?;
            rejected(root, args, invalid_header)?;
            file.set_len(POSITIONAL_INDEX_LIMIT + 1)?;
            rejected(root, args, "repository file size")?;
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn pack_limits_use_u64_before_copy_or_link() -> Result {
    let dir = packed("sha1")?;
    let root = dir.path();
    // Avoid peeling the fixture tag before local transfer starts.
    git(root, &["tag", "-d", "v1"])?;
    let path = index(root)?.with_extension("pack");
    fs::rename(&path, path.with_extension("saved"))?;
    let file = fs::File::create(&path)?;
    // Invalid header, but within the byte limit. Validation must not
    // truncate the size or try to materialize the sparse extent.
    file.set_len(64_u64 << 30)?;
    rejected(root, &["rev-list", "--count", "HEAD"], "pack signature")?;
    file.set_len((64_u64 << 30) + 1)?;
    rejected(root, &["rev-list", "--count", "HEAD"], "pack size")?;
    for args in [
        &["clone", "--no-checkout", ".", "copy"][..],
        &["clone", "--no-hardlinks", "--no-checkout", ".", "copy"],
    ] {
        rejected(root, args, "size limit")?;
        assert!(!root.join("copy").exists());
    }
    Ok(())
}

#[test]
fn packed_history_and_diff_match_git() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = packed(hash)?;
        let root = dir.path();
        git(root, &["commit-graph", "write", "--reachable"])?;
        git(root, &["multi-pack-index", "write"])?;
        same(root, &["rev-list", "--count", "HEAD"])?;
        fs::write(root.join("file.txt"), b"edited\n")?;
        same(root, &["diff", "--name-only"])?;
        same(root, &["status", "--porcelain=v1"])?;
    }
    Ok(())
}

#[test]
fn physical_clone_preserves_multiple_verified_packs() -> Result {
    let dir = packed("sha1")?;
    let root = dir.path();
    git(root, &["commit", "-qm", "second", "--allow-empty"])?;
    git(root, &["repack", "-dq"])?;
    let out = rgit(
        root,
        &["clone", "--no-checkout", "--no-hardlinks", ".", "copy"],
    )?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let copy = root.join("copy");
    assert_eq!(head(&copy)?, head(root)?);
    git(&copy, &["fsck", "--full", "--strict"])?;
    for entry in fs::read_dir(root.join(".git/objects/pack"))? {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|ext| ext == "pack" || ext == "idx")
        {
            assert_eq!(
                fs::read(copy.join(path.strip_prefix(root)?))?,
                fs::read(path)?
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn shallow_clone_streams_a_closed_snapshot() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = packed(hash)?;
        let root = dir.path();
        fs::write(root.join("file.txt"), b"tip")?;
        git(root, &["commit", "-qam", "next"])?;
        git(root, &["repack", "-adq"])?;
        let url = format!("file://{}", root.display());
        let out = rgit(root, &["clone", "--depth=1", "--no-checkout", &url, "copy"])?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let copy = root.join("copy");
        assert_eq!(head(&copy)?, head(root)?);
        assert_eq!(git(&copy, &["rev-list", "--count", "HEAD"])?.stdout, b"1\n");
        assert_eq!(git(&copy, &["show", "HEAD:file.txt"])?.stdout, b"tip");
        git(&copy, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn malformed_pack_never_publishes_a_clone() -> Result {
    let dir = packed("sha1")?;
    let root = dir.path();
    corrupt(&index(root)?.with_extension("pack"))?;
    rejected(root, &["clone", "--no-checkout", ".", "copy"], "checksum")?;
    assert!(!root.join("copy").exists());
    Ok(())
}

#[test]
fn seekable_index_matches_git_for_both_delta_forms() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = fixture(hash)?;
        let root = dir.path();
        let mut content = vec![b'x'; 16_384];
        for change in 0..5 {
            content[change * 3000] = b'A' + change as u8;
            fs::write(root.join("file.txt"), &content)?;
            git(root, &["commit", "-qam", "change"])?;
        }
        for ofs in [false, true] {
            let mut args = vec!["pack-objects", "--stdout", "--all", "--revs"];
            if ofs {
                args.push("--delta-base-offset");
            }
            let pack = git(root, &args)?.stdout;
            fs::write(root.join("source.pack"), pack)?;
            git(root, &["index-pack", "--strict", "source.pack"])?;
            let expected = fs::read(root.join("source.idx"))?;
            let listing = git(root, &["verify-pack", "-v", "source.idx"])?;
            assert!(
                std::str::from_utf8(&listing.stdout)?
                    .lines()
                    .any(|row| row.split_whitespace().count() == 7)
            );
            let out = rgit(root, &["index-pack", "-o", "generated.idx", "source.pack"])?;
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(expected, fs::read(root.join("generated.idx"))?);
            for name in ["source.idx", "generated.idx"] {
                fs::rename(root.join(name), root.join(format!("{name}-{ofs}")))?;
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn shallow_checkout_crosses_batches_before_publishing() -> Result {
    let dir = fixture("sha1")?;
    let root = dir.path();
    fs::create_dir(root.join("nested"))?;
    fs::write(
        root.join(".gitattributes"),
        b"*.txt text eol=crlf merge=union\n",
    )?;
    fs::remove_file(root.join("file.txt"))?;
    for i in 0..2050 {
        fs::write(root.join(format!("nested/{i:04}.txt")), b"line\n")?;
    }
    git(root, &["add", "-A"])?;
    // Disjoint leaves share a case-folded parent on default APFS. Build
    // the exact byte spellings in the index independent of the host.
    let blob = String::from_utf8(git(root, &["rev-parse", ":nested/0000.txt"])?.stdout)?;
    git(
        root,
        &[
            "-c",
            "core.ignorecase=false",
            "update-index",
            "--add",
            "--cacheinfo",
            "100644",
            blob.trim(),
            "Nested/unique.txt",
        ],
    )?;
    git(root, &["commit", "-qm", "wide tree"])?;
    git(root, &["repack", "-adq"])?;
    let url = format!("file://{}", root.display());
    let args = ["clone", "--depth=1", &url, "copy"];
    let copy = root.join("copy");
    #[cfg(debug_assertions)]
    {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global"))
            .env("RGIT_FAILPOINT", "clone.after-checkout-batch:error")
            .args(args)
            .output()?;
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("clone.after-checkout-batch"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!copy.exists());
    }
    let out = rgit(root, &args)?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(head(&copy)?, head(root)?);
    assert_eq!(
        git(&copy, &["ls-files", "-s"])?.stdout,
        git(root, &["ls-files", "-s"])?.stdout
    );
    assert_eq!(fs::read(copy.join("Nested/unique.txt"))?, b"line\r\n");
    assert_eq!(fs::read(copy.join("nested/2049.txt"))?, b"line\r\n");
    assert!(git(&copy, &["status", "--porcelain"])?.stdout.is_empty());
    Ok(())
}
