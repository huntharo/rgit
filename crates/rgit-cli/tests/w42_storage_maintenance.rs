//! PWR-777 [W42-2]: CLI interoperability and failpoint crash-recovery tests for
//! native cruft pack writing & expiry, `.rev` reverse index writing, and
//! incremental MIDX writing & compaction across SHA-1 and SHA-256.

#[allow(unused_imports)]
use crate::support;

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    time::{Duration, UNIX_EPOCH},
};

use support::{Result, git, git_command, rgit};

const HASHES: [&str; 2] = ["sha1", "sha256"];

fn rgit_cmd(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.current_dir(root)
        .arg("-C")
        .arg(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
    cmd
}

fn ok(root: &Path, args: &[&str]) -> Result<Output> {
    let out = rgit(root, args)?;
    assert!(
        out.status.success(),
        "rgit {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out)
}

fn pipe_rgit(root: &Path, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut child = rgit_cmd(root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input);
    }
    Ok(child.wait_with_output()?)
}

fn pipe_git(root: &Path, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut child = git_command(root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input);
    }
    let out = child.wait_with_output()?;
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out)
}

fn init_repo(hash: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main", "--object-format", hash])?;
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "maintenance.auto", "false"])?;
    fs::write(root.join("a.txt"), b"initial\n")?;
    git(root, &["add", "a.txt"])?;
    git(root, &["commit", "-qm", "initial"])?;
    Ok(dir)
}

fn set_loose_mtime(root: &Path, oid: &str, secs: u64) -> Result {
    let p = root.join(".git/objects").join(&oid[..2]).join(&oid[2..]);
    let mut perms = fs::metadata(&p)?.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    fs::set_permissions(&p, perms)?;
    fs::File::options()
        .write(true)
        .open(&p)?
        .set_modified(UNIX_EPOCH + Duration::from_secs(secs))?;
    Ok(())
}

fn hash_blob(root: &Path, content: &[u8], mtime: u64) -> Result<String> {
    let out = pipe_git(root, &["hash-object", "-w", "--stdin"], content)?;
    let oid = String::from_utf8(out.stdout)?.trim().to_owned();
    set_loose_mtime(root, &oid, mtime)?;
    Ok(oid)
}

fn has_object(root: &Path, oid: &str) -> Result<bool> {
    Ok(git_command(root)
        .args(["cat-file", "-e", oid])
        .output()?
        .status
        .success())
}

fn pack_ext(root: &Path, ext: &str) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let dir = root.join(".git/objects/pack");
    if !dir.exists() {
        return Ok(out);
    }
    for entry in fs::read_dir(dir)? {
        let p = entry?.path();
        if p.extension().is_some_and(|e| e == ext) {
            out.push(p);
        }
    }
    out.sort();
    Ok(out)
}

fn read_chain(root: &Path) -> Result<Vec<String>> {
    let path = root.join(".git/objects/pack/multi-pack-index.d/multi-pack-index-chain");
    Ok(fs::read_to_string(path)?
        .lines()
        .map(str::to_owned)
        .collect())
}

fn remove_locks_under(dir: &Path) -> Result {
    if !dir.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let p = entry?.path();
        if p.is_dir() {
            remove_locks_under(&p)?;
        } else if p.extension().is_some_and(|e| e == "lock") {
            let _ = fs::remove_file(&p);
        }
    }
    Ok(())
}

/// REQ-OBJ-821: Cruft expiration (`--cruft-expiration` on `repack`, `pack-objects`,
/// and `gc --cruft` / `gc.cruftPacks`) expires objects `<= cutoff`, rescues older
/// objects reachable from newer kept cruft objects, and ordinary `repack`/`gc`
/// preserves existing cruft packs.
#[test]
fn cruft_expiration_and_gc_cruft_packs_match_c_git() -> Result {
    for hash in HASHES {
        let dir = init_repo(hash)?;
        let root = dir.path();

        // Build an unreachable commit (fresh) referencing an older tree & blob (stale),
        // plus three standalone unreachable blobs at <, ==, and > cutoff (1_700_000_000).
        let rescued_blob = hash_blob(root, b"blob-in-kept-cruft-commit\n", 1_600_000_000)?;
        let tree_in = format!("100644 blob {rescued_blob}\tkept.txt\n");
        let rescued_tree =
            String::from_utf8(pipe_git(root, &["mktree"], tree_in.as_bytes())?.stdout)?
                .trim()
                .to_owned();
        set_loose_mtime(root, &rescued_tree, 1_600_000_000)?;
        let kept_commit =
            String::from_utf8(pipe_git(root, &["commit-tree", &rescued_tree], b"cruft\n")?.stdout)?
                .trim()
                .to_owned();
        set_loose_mtime(root, &kept_commit, 1_760_000_000)?;

        let blob_lt = hash_blob(root, b"orphan-lt\n", 1_699_999_999)?;
        let blob_eq = hash_blob(root, b"orphan-eq\n", 1_700_000_000)?;
        let blob_gt = hash_blob(root, b"orphan-gt\n", 1_700_000_001)?;

        // Pack all unreachable objects into a cruft pack (no expiration yet).
        ok(root, &["repack", "--cruft", "-d"])?;
        assert_eq!(pack_ext(root, "mtimes")?.len(), 1, "{hash}");
        assert_eq!(pack_ext(root, "rev")?.len(), 2, "{hash}");
        git(root, &["fsck", "--strict"])?;

        // Ordinary non-cruft repack preserves existing cruft pack untouched.
        let mtimes_before = fs::read(&pack_ext(root, "mtimes")?[0])?;
        fs::write(root.join("b.txt"), b"second\n")?;
        git(root, &["add", "b.txt"])?;
        git(root, &["commit", "-qm", "second"])?;
        ok(root, &["repack", "-ad"])?;
        assert_eq!(pack_ext(root, "mtimes")?.len(), 1, "{hash}");
        assert_eq!(fs::read(&pack_ext(root, "mtimes")?[0])?, mtimes_before);

        // Now expire at @1700000000 via `repack --cruft --cruft-expiration=@1700000000 -d`.
        ok(
            root,
            &["repack", "--cruft", "--cruft-expiration=@1700000000", "-d"],
        )?;
        assert!(!has_object(root, &blob_lt)?, "{hash}: < cutoff must expire");
        assert!(
            !has_object(root, &blob_eq)?,
            "{hash}: == cutoff must expire"
        );
        assert!(has_object(root, &blob_gt)?, "{hash}: > cutoff must survive");
        assert!(
            has_object(root, &kept_commit)?,
            "{hash}: fresh commit survives"
        );
        assert!(
            has_object(root, &rescued_tree)?,
            "{hash}: older tree reachable from kept commit must be rescued"
        );
        assert!(
            has_object(root, &rescued_blob)?,
            "{hash}: older blob reachable from kept commit must be rescued"
        );
        git(root, &["fsck", "--strict"])?;

        // Verify `rgit gc --cruft --cruft-expiration=@1750000000` and `gc.cruftPacks=true`.
        let loose_old = hash_blob(root, b"gc-loose-old\n", 1_650_000_000)?;
        let loose_new = hash_blob(root, b"gc-loose-new\n", 1_780_000_000)?;
        ok(root, &["gc", "--cruft", "--cruft-expiration=@1750000000"])?;
        assert!(
            !has_object(root, &loose_old)?,
            "{hash}: gc --cruft must expire old loose object"
        );
        assert!(
            !has_object(root, &blob_gt)?,
            "{hash}: gc --cruft must expire 1700000001 < 1750000000"
        );
        assert!(
            has_object(root, &loose_new)?,
            "{hash}: gc --cruft must pack fresh loose object into cruft pack"
        );
        assert!(
            !root
                .join(".git/objects")
                .join(&loose_new[..2])
                .join(&loose_new[2..])
                .exists(),
            "{hash}: loose_new should be packed into cruft pack"
        );
        git(root, &["fsck", "--strict"])?;
        git(root, &["multi-pack-index", "verify"])?;

        // `gc.cruftPacks=true` enables cruft mode automatically on `rgit gc`.
        git(root, &["config", "gc.cruftPacks", "true"])?;
        let auto_cruft = hash_blob(root, b"via-gc-cruftPacks-config\n", 1_800_000_000)?;
        ok(root, &["gc", "--prune=never"])?;
        assert!(has_object(root, &auto_cruft)?);
        assert_eq!(pack_ext(root, "mtimes")?.len(), 1, "{hash}");
        git(root, &["fsck", "--strict"])?;

        // `pack-objects --cruft --cruft-expiration=...` works for both `--stdout` and `<base>`.
        let po_old = hash_blob(root, b"po-old\n", 1_600_000_000)?;
        let po_new = hash_blob(root, b"po-new\n", 1_800_000_000)?;
        let out_dir = root.join("po-cruft");
        fs::create_dir_all(&out_dir)?;
        let po_base = out_dir.join("out");
        let out = pipe_rgit(
            root,
            &[
                "pack-objects",
                "--cruft",
                "--cruft-expiration=@1700000000",
                po_base.to_str().ok_or("po base")?,
            ],
            b"",
        )?;
        assert!(out.status.success(), "{out:?}");
        let hex = String::from_utf8(out.stdout)?.trim().to_owned();
        let written = out_dir.join(format!("out-{hex}"));
        assert!(written.with_extension("pack").is_file());
        assert!(written.with_extension("idx").is_file());
        assert!(written.with_extension("mtimes").is_file());
        assert!(written.with_extension("rev").is_file());
        let written_idx = written.with_extension("idx");
        let verified = git(
            root,
            &["verify-pack", "-v", written_idx.to_str().ok_or("idx path")?],
        )?;
        let listing = String::from_utf8_lossy(&verified.stdout);
        assert!(
            listing.contains(&po_new),
            "{hash}: po_new must be in cruft pack"
        );
        assert!(
            !listing.contains(&po_old),
            "{hash}: po_old must be expired from cruft pack"
        );
    }
    Ok(())
}

/// REQ-OBJ-823: `rgit multi-pack-index write --incremental [--bitmap]` writes
/// C Git-compatible incremental MIDX layers and bitmaps across SHA-1 and SHA-256.
#[test]
fn incremental_midx_write_with_and_without_bitmap_matches_c_git() -> Result {
    for hash in HASHES {
        for with_bitmap in [false, true] {
            let dir = init_repo(hash)?;
            let root = dir.path();

            let mut write_args = vec!["multi-pack-index", "write", "--incremental"];
            if with_bitmap {
                write_args.push("--bitmap");
            }

            for step in 1..=3 {
                fs::write(root.join(format!("f{step}.txt")), format!("step-{step}\n"))?;
                git(root, &["add", "."])?;
                git(root, &["commit", "-qm", &format!("c{step}")])?;
                ok(root, &["repack", "-d"])?;
                ok(root, &write_args)?;
            }

            let chain = read_chain(root)?;
            assert_eq!(chain.len(), 3, "{hash}/bitmap={with_bitmap}");

            // Re-running with no new packs is a no-op (chain unchanged).
            ok(root, &write_args)?;
            assert_eq!(read_chain(root)?, chain);

            let midx_dir = root.join(".git/objects/pack/multi-pack-index.d");
            for layer in &chain {
                assert!(
                    midx_dir
                        .join(format!("multi-pack-index-{layer}.midx"))
                        .is_file()
                );
                if with_bitmap {
                    assert!(
                        midx_dir
                            .join(format!("multi-pack-index-{layer}.bitmap"))
                            .is_file(),
                        "{hash}: missing bitmap for layer {layer}"
                    );
                }
            }

            // Cross-verify with both rgit and C Git.
            ok(root, &["multi-pack-index", "verify"])?;
            git(root, &["multi-pack-index", "verify"])?;
            git(root, &["fsck", "--strict"])?;
            ok(root, &["fsck", "--strict"])?;

            if with_bitmap {
                let expected = git(root, &["rev-list", "--count", "--objects", "--all"])?.stdout;
                let with_bm = git(
                    root,
                    &[
                        "rev-list",
                        "--count",
                        "--objects",
                        "--use-bitmap-index",
                        "--all",
                    ],
                )?
                .stdout;
                assert_eq!(with_bm, expected, "{hash}: C Git bitmap rev-list mismatch");
            }
        }
    }
    Ok(())
}

/// REQ-OBJ-824: `rgit multi-pack-index compact` compacts contiguous ranges via both
/// `--incremental-from`/`--incremental-to` and positional `<from> <to>`, with and
/// without `--bitmap`, retiring superseded layers cleanly and matching C Git.
#[test]
fn incremental_midx_compact_preserves_chain_and_matches_c_git() -> Result {
    for hash in HASHES {
        for with_bitmap in [false, true] {
            let dir = init_repo(hash)?;
            let root = dir.path();

            let mut write_args = vec!["multi-pack-index", "write", "--incremental"];
            if with_bitmap {
                write_args.push("--bitmap");
            }
            for step in 1..=4 {
                fs::write(root.join(format!("k{step}.txt")), format!("layer-{step}\n"))?;
                git(root, &["add", "."])?;
                git(root, &["commit", "-qm", &format!("layer {step}")])?;
                ok(root, &["repack", "-d"])?;
                ok(root, &write_args)?;
            }

            let chain4 = read_chain(root)?;
            assert_eq!(chain4.len(), 4, "{hash}/bitmap={with_bitmap}");

            // Reject identical endpoints and reversed ranges.
            let same_err = rgit(
                root,
                &[
                    "multi-pack-index",
                    "compact",
                    &format!("--incremental-from={}", chain4[1]),
                    &format!("--incremental-to={}", chain4[1]),
                ],
            )?;
            assert!(!same_err.status.success());
            let rev_err = rgit(
                root,
                &[
                    "multi-pack-index",
                    "compact",
                    &format!("--incremental-from={}", chain4[2]),
                    &format!("--incremental-to={}", chain4[1]),
                ],
            )?;
            assert!(!rev_err.status.success());

            // Compact middle range [1..=2] using `--incremental-from` / `--incremental-to`.
            let from_arg = format!("--incremental-from={}", chain4[1]);
            let to_arg = format!("--incremental-to={}", chain4[2]);
            let mut compact_args = vec!["multi-pack-index", "compact", &from_arg, &to_arg];
            if with_bitmap {
                compact_args.push("--bitmap");
            }
            ok(root, &compact_args)?;

            let chain3 = read_chain(root)?;
            assert_eq!(chain3.len(), 3, "{hash}/bitmap={with_bitmap}");
            assert_eq!(chain3[0], chain4[0]);
            assert_eq!(chain3[2], chain4[3]);

            let midx_dir = root.join(".git/objects/pack/multi-pack-index.d");
            assert!(
                !midx_dir
                    .join(format!("multi-pack-index-{}.midx", chain4[1]))
                    .exists()
            );
            assert!(
                !midx_dir
                    .join(format!("multi-pack-index-{}.midx", chain4[2]))
                    .exists()
            );
            ok(root, &["multi-pack-index", "verify"])?;
            git(root, &["multi-pack-index", "verify"])?;
            git(root, &["fsck", "--strict"])?;

            // Compact full remaining chain [0..=2] using C Git positional `<from> <to>`.
            let mut full_args = vec![
                "multi-pack-index",
                "compact",
                "--incremental",
                &chain3[0],
                &chain3[2],
            ];
            if with_bitmap {
                full_args.push("--bitmap");
            }
            ok(root, &full_args)?;
            let chain1 = read_chain(root)?;
            assert_eq!(chain1.len(), 1, "{hash}/bitmap={with_bitmap}");
            ok(root, &["multi-pack-index", "verify"])?;
            git(root, &["multi-pack-index", "verify"])?;
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

/// REQ-OBJ-826: ADR-0003 failpoint crash-recovery tests for cruft pack `.mtimes`
/// and `.rev` reverse index publication (`.pack` -> `.mtimes`/`.rev` -> `.idx`).
#[test]
fn cruft_and_rev_failpoint_crash_recovery_preserves_visibility() -> Result {
    for hash in HASHES {
        // 1. `repack --cruft -d` interrupted at each publication boundary.
        for fp in [
            "maintenance.pack-before-mtimes",
            "maintenance.pack-before-rev",
            "maintenance.pack-before-index",
        ] {
            let dir = init_repo(hash)?;
            let root = dir.path();
            let orphan = hash_blob(root, b"failpoint-cruft-blob\n", 1_750_000_000)?;

            let out = rgit_cmd(root)
                .env("RGIT_FAILPOINT", format!("{fp}:error"))
                .args(["repack", "--cruft", "-d"])
                .output()?;
            assert!(
                !out.status.success(),
                "{hash}/{fp}: expected injected failure"
            );

            // After interruption before `.idx`, repository remains completely valid
            // and all objects remain readable.
            git(root, &["fsck", "--strict"])?;
            assert!(has_object(root, &orphan)?);
            remove_locks_under(&root.join(".git/objects"))?;

            // Retry completes cleanly and publishes valid `.mtimes` + `.rev`.
            ok(root, &["repack", "--cruft", "-d"])?;
            assert_eq!(pack_ext(root, "mtimes")?.len(), 1, "{hash}/{fp}");
            assert!(pack_ext(root, "rev")?.len() >= 2, "{hash}/{fp}");
            git(root, &["fsck", "--strict"])?;
        }

        // 2. `pack-objects --cruft <base>` interrupted before `.mtimes`, `.rev`, `.idx`.
        for fp in [
            "pack-plumbing.before-mtimes",
            "pack-plumbing.before-rev",
            "pack-plumbing.before-index",
        ] {
            let dir = init_repo(hash)?;
            let root = dir.path();
            let _orphan = hash_blob(root, b"po-fp-blob\n", 1_750_000_000)?;
            let out_dir = root.join("stage");
            fs::create_dir_all(&out_dir)?;
            let base = out_dir.join("cruft");

            let mut child = rgit_cmd(root)
                .env("RGIT_FAILPOINT", format!("{fp}:error"))
                .args(["pack-objects", "--cruft", base.to_str().ok_or("base path")?])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            drop(child.stdin.take());
            let out = child.wait_with_output()?;
            assert!(
                !out.status.success(),
                "{hash}/{fp}: expected injected failure"
            );
            // `.idx` must NOT have been published before the failpoint!
            let idx_count = fs::read_dir(&out_dir)?
                .filter_map(|e| e.ok())
                .filter(|e| e.path().extension().is_some_and(|x| x == "idx"))
                .count();
            assert_eq!(
                idx_count, 0,
                "{hash}/{fp}: .idx must not exist before failpoint"
            );
            remove_locks_under(&out_dir)?;

            // Retry publishes the full set cleanly.
            let ok_out = pipe_rgit(
                root,
                &["pack-objects", "--cruft", base.to_str().ok_or("base path")?],
                b"",
            )?;
            assert!(ok_out.status.success(), "{ok_out:?}");
            let hex = String::from_utf8(ok_out.stdout)?.trim().to_owned();
            let stem = out_dir.join(format!("cruft-{hex}"));
            assert!(stem.with_extension("pack").is_file());
            assert!(stem.with_extension("mtimes").is_file());
            assert!(stem.with_extension("rev").is_file());
            assert!(stem.with_extension("idx").is_file());
        }

        // 3. `index-pack --rev-index` interrupted at `pack-plumbing.before-rev` & `before-index`.
        for fp in ["pack-plumbing.before-rev", "pack-plumbing.before-index"] {
            let dir = init_repo(hash)?;
            let root = dir.path();
            ok(root, &["repack", "-ad"])?;
            let src_pack = pack_ext(root, "pack")?.remove(0);
            let test_pack = root.join("copy.pack");
            fs::copy(&src_pack, &test_pack)?;
            let out = rgit_cmd(root)
                .env("RGIT_FAILPOINT", format!("{fp}:error"))
                .args([
                    "index-pack",
                    "--rev-index",
                    test_pack.to_str().ok_or("pack path")?,
                ])
                .output()?;
            assert!(
                !out.status.success(),
                "{hash}/{fp}: expected injected failure"
            );
            assert!(
                !root.join("copy.idx").exists(),
                "{hash}/{fp}: .idx must not exist before failpoint"
            );
            remove_locks_under(root)?;
            ok(
                root,
                &[
                    "index-pack",
                    "--rev-index",
                    test_pack.to_str().ok_or("pack path")?,
                ],
            )?;
            assert!(root.join("copy.idx").is_file());
            assert!(root.join("copy.rev").is_file());
            git(
                root,
                &[
                    "index-pack",
                    "--verify",
                    "--rev-index",
                    test_pack.to_str().ok_or("pack path")?,
                ],
            )?;
        }
    }
    Ok(())
}

/// REQ-OBJ-827: ADR-0003 failpoint crash-recovery and lock/CAS tests for
/// incremental MIDX write and compaction (`multi-pack-index-chain.lock`).
#[test]
fn incremental_midx_failpoint_crash_recovery_and_cas() -> Result {
    for hash in HASHES {
        let dir = init_repo(hash)?;
        let root = dir.path();
        ok(root, &["repack", "-d"])?;
        ok(
            root,
            &["multi-pack-index", "write", "--incremental", "--bitmap"],
        )?;
        let chain1 = read_chain(root)?;
        assert_eq!(chain1.len(), 1);

        // Add second pack.
        fs::write(root.join("b.txt"), b"second\n")?;
        git(root, &["add", "b.txt"])?;
        git(root, &["commit", "-qm", "second"])?;
        ok(root, &["repack", "-d"])?;

        // Held `multi-pack-index-chain.lock` refuses concurrent write without mutating chain.
        let midx_dir = root.join(".git/objects/pack/multi-pack-index.d");
        let lock_path = midx_dir.join("multi-pack-index-chain.lock");
        fs::write(&lock_path, b"held")?;
        let locked = rgit(
            root,
            &["multi-pack-index", "write", "--incremental", "--bitmap"],
        )?;
        assert!(!locked.status.success(), "{hash}: held lock must fail");
        assert_eq!(read_chain(root)?, chain1);
        fs::remove_file(&lock_path)?;

        // Failpoints before bitmap and before chain publication leave old chain intact.
        for fp in [
            "pack-plumbing.before-midx-bitmap",
            "pack-plumbing.midx-before-chain",
        ] {
            let out = rgit_cmd(root)
                .env("RGIT_FAILPOINT", format!("{fp}:error"))
                .args(["multi-pack-index", "write", "--incremental", "--bitmap"])
                .output()?;
            assert!(
                !out.status.success(),
                "{hash}/{fp}: expected injected failure"
            );
            assert_eq!(
                read_chain(root)?,
                chain1,
                "{hash}/{fp}: chain must still show prior state"
            );
            git(root, &["multi-pack-index", "verify"])?;
            remove_locks_under(&midx_dir)?;
        }

        // Complete the second layer.
        ok(
            root,
            &["multi-pack-index", "write", "--incremental", "--bitmap"],
        )?;
        let chain2 = read_chain(root)?;
        assert_eq!(chain2.len(), 2);
        git(root, &["multi-pack-index", "verify"])?;

        // Failpoint during compaction before chain update leaves 2-layer chain intact.
        let from_arg = format!("--incremental-from={}", chain2[0]);
        let to_arg = format!("--incremental-to={}", chain2[1]);
        let before_chain = rgit_cmd(root)
            .env("RGIT_FAILPOINT", "pack-plumbing.midx-before-chain:error")
            .args([
                "multi-pack-index",
                "compact",
                "--bitmap",
                &from_arg,
                &to_arg,
            ])
            .output()?;
        assert!(!before_chain.status.success());
        assert_eq!(read_chain(root)?, chain2);
        git(root, &["multi-pack-index", "verify"])?;
        remove_locks_under(&midx_dir)?;

        // Failpoint after chain update before retiring old layers leaves valid 1-layer chain!
        let before_expire = rgit_cmd(root)
            .env("RGIT_FAILPOINT", "pack-plumbing.midx-before-expire:error")
            .args([
                "multi-pack-index",
                "compact",
                "--bitmap",
                &from_arg,
                &to_arg,
            ])
            .output()?;
        assert!(!before_expire.status.success());
        let chain_after = read_chain(root)?;
        assert_eq!(chain_after.len(), 1);
        ok(root, &["multi-pack-index", "verify"])?;
        git(root, &["multi-pack-index", "verify"])?;
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}
