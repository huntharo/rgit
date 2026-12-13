//! PWR-650. Clean-room pack and maintenance oracles. C Git independently
//! indexes emitted streams so compression and record order need not match.
use crate::{
    lifecycle_support::sha,
    support::{Result, git, git_command, rgit, same},
};
use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};
use tempfile::{TempDir, tempdir};

pub(super) const PACK: &str = ".git/objects/pack";
pub(super) const HASHES: [&str; 2] = ["sha1", "sha256"];

pub(super) fn success(out: Output, args: &[&str]) -> Result<Vec<u8>> {
    if !out.status.success() {
        return Err(format!(
            "{args:?} {:?}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(out.stdout)
}

pub(super) fn native(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    success(rgit(root, args)?, args)
}

pub(super) fn reference(root: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(git(root, args)?.stdout)?
        .trim_end()
        .to_owned())
}

pub(super) fn pipe(root: &Path, ours: bool, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut command = if ours {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
        cmd.current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"));
        cmd
    } else {
        git_command(root)
    };
    let mut child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("stdin")?;
    std::thread::scope(|scope| -> Result<Output> {
        let sent = scope.spawn(move || stdin.write_all(input));
        let output = child.wait_with_output()?;
        let sent = sent.join().map_err(|_| "input thread")?;
        if output.status.success() {
            sent?;
        }
        Ok(output)
    })
}

pub(super) fn commit(root: &Path, n: usize) -> Result {
    fs::create_dir_all(root.join("dir"))?;
    fs::write(root.join("dir/data"), vec![n as u8; n * 64])?;
    fs::write(root.join("tiny"), b"abc")?;
    git(root, &["add", "dir", "tiny"])?;
    git(root, &["commit", "-qm", &format!("step {n}")])?;
    Ok(())
}

pub(super) fn repo(hash: &str, refs: &str) -> Result<TempDir> {
    let dir = tempdir()?;
    let root = dir.path();
    git(
        root,
        &[
            "init",
            "-qb",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            refs,
        ],
    )?;
    git(root, &["config", "maintenance.auto", "false"])?;
    commit(root, 1)?;
    Ok(dir)
}

pub(super) fn packs(root: &Path, ext: &str) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(root.join(PACK))? {
        let name = Path::new(PACK).join(entry?.file_name());
        if name.extension().is_some_and(|e| e == ext) {
            paths.push(name);
        }
    }
    paths.sort();
    Ok(paths)
}

pub(super) fn verify(root: &Path) -> Result {
    for idx in packs(root, "idx")? {
        git(root, &["verify-pack", idx.to_str().ok_or("index name")?])?;
    }
    if root.join(PACK).join("multi-pack-index").exists() {
        git(root, &["multi-pack-index", "verify"])?;
    }
    git(root, &["commit-graph", "verify"])?;
    git(root, &["fsck", "--strict"])?;
    Ok(())
}

pub(super) fn inspect(root: &Path, bytes: &[u8]) -> Result<BTreeSet<String>> {
    assert_eq!(&bytes[..8], b"PACK\0\0\0\x02");
    let dir = tempfile::Builder::new()
        .prefix("inspect-")
        .tempdir_in(root)?;
    let file = dir.path().strip_prefix(root)?.join("stream.pack");
    fs::write(root.join(&file), bytes)?;
    git(root, &["index-pack", file.to_str().ok_or("pack name")?])?;
    let idx = file.with_extension("idx");
    let list = reference(
        root,
        &["verify-pack", "-v", idx.to_str().ok_or("idx name")?],
    )?;
    let ids: BTreeSet<_> = list
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|s| matches!(s.len(), 40 | 64))
        .map(str::to_owned)
        .collect();
    assert_eq!(
        ids.len(),
        u32::from_be_bytes(bytes[8..12].try_into()?) as usize
    );
    Ok(ids)
}

pub(super) fn compare(root: &Path, args: &[&str], input: &[u8]) -> Result<usize> {
    let expected = inspect(root, &success(pipe(root, false, args, input)?, args)?)?;
    let actual = inspect(root, &success(pipe(root, true, args, input)?, args)?)?;
    assert_eq!(actual, expected, "{args:?}");
    Ok(actual.len())
}

pub(super) fn reject(root: &Path, args: &[&str], input: &[u8]) -> Result {
    for ours in [false, true] {
        let out = pipe(root, ours, args, input)?;
        assert!(
            !out.status.success() && out.stdout.is_empty(),
            "ours={ours} {args:?}: {out:?}"
        );
    }
    Ok(())
}

// upstream=t5300
#[test]
fn pack_v2_named_and_streamed_records() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        commit(root, 2)?;
        let objects = git(root, &["rev-list", "--objects", "HEAD"])?.stdout;
        assert_eq!(
            compare(
                root,
                &["pack-objects", "--stdout", "--delta-base-offset"],
                &objects
            )?,
            9
        );
        let name = String::from_utf8(native(
            root,
            &[
                "pack-objects",
                "--all",
                "--index-version=2",
                ".git/objects/pack/pack",
            ],
        )?)?;
        let idx = format!("{PACK}/pack-{}.idx", name.trim());
        assert_eq!(&fs::read(root.join(&idx))?[..8], b"\xfftOc\0\0\0\x02");
        same(root, &["verify-pack", "-v", &idx])?;
        git(root, &["prune-packed"])?;
        same(root, &["cat-file", "-p", "HEAD:dir/data"])?;
        verify(root)?;
    }
    Ok(())
}

// upstream=t5302
#[test]
fn forced_large_offsets_and_corruption() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        let data = git(root, &["pack-objects", "--stdout", "--all"])?.stdout;
        fs::write(root.join("wide.pack"), &data)?;
        let args = ["index-pack", "--index-version=2,12", "wide.pack"];
        let expected = git(root, &args)?.stdout;
        let index = fs::read(root.join("wide.idx"))?;
        let width = if hash == "sha1" { 20 } else { 32 };
        let count = u32::from_be_bytes(data[8..12].try_into()?) as usize;
        assert_eq!(
            index.len(),
            1032 + count * (width + 8) + (count - 1) * 8 + 2 * width
        );
        same(root, &["verify-pack", "-v", "wide.idx"])?;
        assert_eq!(native(root, &args)?, expected);
        assert_eq!(fs::read(root.join("wide.idx"))?, index);
        git(root, &["verify-pack", "wide.idx"])?;
        let args = [
            "index-pack",
            "--stdin",
            "--strict",
            "--index-version=2,12",
            "stream.pack",
        ];
        success(pipe(root, true, &args, &data)?, &args)?;
        assert_eq!(fs::read(root.join("stream.idx"))?, index);
        git(root, &["verify-pack", "stream.idx"])?;
        let mut corrupt = index.clone();
        let table = 1032 + count * (width + 4);
        let slot = (0..count)
            .map(|row| table + row * 4)
            .find(|&i| corrupt[i] & 0x80 != 0)
            .ok_or("wide slot")?;
        // Keep the digest valid to force the reader through offset validation.
        corrupt[slot..slot + 4].fill(0xff);
        corrupt.truncate(corrupt.len() - width);
        corrupt.extend(digest(&corrupt, width));
        replace(&root.join("wide.idx"), &corrupt)?;
        for ours in [false, true] {
            assert!(
                !pipe(root, ours, &["verify-pack", "wide.idx"], b"")?
                    .status
                    .success()
            );
        }
        replace(&root.join("wide.idx"), &index)?;
        let mut damaged = data;
        damaged[14] ^= 1;
        fs::write(root.join("wide.pack"), damaged)?;
        for ours in [false, true] {
            assert!(
                !pipe(root, ours, &["verify-pack", "wide.idx"], b"")?
                    .status
                    .success()
            );
        }
    }
    Ok(())
}

// upstream=t5307
#[test]
fn absent_parent_aborts_before_publication() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        let parent = reference(root, &["rev-parse", "HEAD"])?;
        commit(root, 2)?;
        fs::rename(
            root.join(".git/objects")
                .join(&parent[..2])
                .join(&parent[2..]),
            root.join("missing"),
        )?;
        reject(
            root,
            &["pack-objects", "--revs", ".git/objects/pack/pack"],
            b"HEAD\n",
        )?;
        assert_eq!(fs::read_dir(root.join(PACK))?.count(), 0);
        for ours in [false, true] {
            assert!(
                !pipe(root, ours, &["fsck", "--strict"], b"")?
                    .status
                    .success()
            );
        }
    }
    Ok(())
}

// upstream=t5317
#[test]
fn filtered_pack_membership_matches_git() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        commit(root, 2)?;
        git(root, &["repack", "-adb"])?;
        for filter in [
            "blob:none",
            "blob:limit=64",
            "tree:0",
            "tree:1",
            "combine:tree:2+blob:limit=65",
        ] {
            let count = compare(
                root,
                &[
                    "pack-objects",
                    "--stdout",
                    "--revs",
                    "--use-bitmap-index",
                    &format!("--filter={filter}"),
                ],
                b"HEAD\n",
            )?;
            assert!((2..9).contains(&count));
        }
        let mut named = Vec::new();
        for (ours, prefix) in [(false, "reference"), (true, "native")] {
            let args = ["pack-objects", "--revs", "--filter=blob:none", prefix];
            let id = success(pipe(root, ours, &args, b"HEAD\n")?, &args)?;
            let base = format!("{prefix}-{}", std::str::from_utf8(&id)?.trim());
            git(root, &["verify-pack", &format!("{base}.idx")])?;
            named.push(inspect(
                root,
                &fs::read(root.join(format!("{base}.pack")))?,
            )?);
        }
        assert_eq!(named[0], named[1]);
        reject(
            root,
            &[
                "pack-objects",
                "--stdout",
                "--revs",
                "--filter=blob:limit=bad",
            ],
            b"HEAD\n",
        )?;
        let args = [
            "pack-objects",
            "--stdout",
            "--revs",
            "--filter=tree:2",
            "--filter=blob:none",
        ];
        assert_eq!(compare(root, &args, b"HEAD\n")?, 6);
        verify(root)?;

        // A missing blob is only admissible under the selected missing policy.
        commit(root, 3)?;
        let blob = reference(root, &["rev-parse", "HEAD:dir/data"])?;
        let path = root.join(".git/objects").join(&blob[..2]).join(&blob[2..]);
        fs::rename(&path, root.join("missing-blob"))?;
        let args = [
            "pack-objects",
            "--stdout",
            "--revs",
            "--no-use-bitmap-index",
            "--missing=allow-any",
        ];
        assert_eq!(compare(root, &args, b"HEAD\n")?, 12);
        fs::rename(root.join("missing-blob"), path)?;
        verify(root)?;
    }
    Ok(())
}

fn bitmap_queries(root: &Path) -> Result {
    for args in [
        &["rev-list", "--use-bitmap-index", "--count", "--all"][..],
        &[
            "rev-list",
            "--use-bitmap-index",
            "--objects",
            "--count",
            "HEAD",
            "^HEAD~1",
        ],
    ] {
        same(root, args)?;
    }
    let args = [
        "rev-list",
        "--use-bitmap-index",
        "--objects",
        "--no-object-names",
        "--all",
    ];
    let expected = reference(root, &args)?;
    let actual = String::from_utf8(native(root, &args)?)?;
    assert_eq!(
        actual.lines().collect::<BTreeSet<_>>(),
        expected.lines().collect::<BTreeSet<_>>()
    );
    assert_eq!(actual.lines().count(), expected.lines().count());
    native(root, &["fsck", "--strict"])?;
    verify(root)
}

// upstream=t5310
#[test]
fn single_pack_bitmap_subtraction() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        commit(root, 2)?;
        native(root, &["repack", "-adb"])?;
        assert_eq!(packs(root, "bitmap")?.len(), 1);
        git(root, &["rev-list", "--test-bitmap", "HEAD"])?;
        bitmap_queries(root)?;
        compare(
            root,
            &["pack-objects", "--stdout", "--use-bitmap-index", "--revs"],
            b"HEAD\n^HEAD~1\n",
        )?;
    }
    Ok(())
}

fn two_packs(hash: &str) -> Result<TempDir> {
    let dir = repo(hash, "files")?;
    let root = dir.path();
    git(root, &["repack", "-ad"])?;
    commit(root, 2)?;
    git(root, &["repack", "-d"])?;
    assert_eq!(packs(root, "pack")?.len(), 2);
    Ok(dir)
}

// upstream=t5326
#[test]
fn preferred_pack_bitmap_round_trip() -> Result {
    for hash in HASHES {
        let dir = two_packs(hash)?;
        let root = dir.path();
        let names = packs(root, "pack")?;
        let name = names[1]
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("pack")?;
        native(
            root,
            &[
                "multi-pack-index",
                "write",
                "--bitmap",
                "--preferred-pack",
                name,
            ],
        )?;
        assert_eq!(packs(root, "bitmap")?.len(), 1);
        git(root, &["rev-list", "--test-bitmap", "HEAD"])?;
        bitmap_queries(root)?;
    }
    Ok(())
}

pub(super) fn digest(data: &[u8], width: usize) -> Vec<u8> {
    if width == 20 {
        sha::sha1(data).to_vec()
    } else {
        sha::sha256(data).to_vec()
    }
}

pub(super) fn replace(path: &Path, data: &[u8]) -> Result {
    let mut permissions = fs::metadata(path)?.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions)?;
    fs::write(path, data)?;
    Ok(())
}

// upstream=t5327
#[test]
fn external_reverse_index_controls_bitmap_order() -> Result {
    for hash in HASHES {
        let dir = two_packs(hash)?;
        let root = dir.path();
        git(root, &["multi-pack-index", "write", "--bitmap"])?;
        // Move C Git's embedded reverse table to the legacy .rev layout.
        // Leave an unknown optional chunk in its place, then rebind both checksums.
        let path = root.join(PACK).join("multi-pack-index");
        let mut midx = fs::read(&path)?;
        let width = if hash == "sha1" { 20 } else { 32 };
        midx.truncate(midx.len() - width);
        let at = (12..12 + usize::from(midx[6]) * 12)
            .step_by(12)
            .find(|&i| &midx[i..i + 4] == b"RIDX")
            .ok_or("RIDX")?;
        let start = u64::from_be_bytes(midx[at + 4..at + 12].try_into()?) as usize;
        let end = u64::from_be_bytes(midx[at + 16..at + 24].try_into()?) as usize;
        midx[at] = b'X';
        let id = digest(&midx, width);
        let hex = sha::hex(&id);
        let base = root.join(PACK).join(format!("multi-pack-index-{hex}"));
        let mut rev = b"RIDX\0\0\0\x01\0\0\0".to_vec();
        rev.push(midx[5]);
        rev.extend_from_slice(&midx[start..end]);
        rev.extend_from_slice(&id);
        rev.extend(digest(&rev, width));
        fs::write(base.with_extension("rev"), &rev)?;
        let old = root.join(&packs(root, "bitmap")?[0]);
        let mut bitmap = fs::read(&old)?;
        bitmap.truncate(bitmap.len() - width);
        bitmap[12..12 + width].copy_from_slice(&id);
        bitmap.extend(digest(&bitmap, width));
        fs::write(base.with_extension("bitmap"), bitmap)?;
        midx.extend(id);
        replace(&path, &midx)?;
        bitmap_queries(root)?;
        // A repeated position with a valid trailer must never answer queries.
        rev.copy_within(12..16, 16);
        rev.truncate(rev.len() - width);
        rev.extend(digest(&rev, width));
        fs::write(base.with_extension("rev"), rev)?;
        assert!(!rgit(root, &["fsck", "--strict"])?.status.success());
    }
    Ok(())
}

// upstream=t5333
#[test]
fn pseudo_merge_and_lookup_extensions_coexist() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        for i in 2..=5 {
            git(root, &["branch", &format!("side{i}")])?;
            commit(root, i)?;
        }
        for (key, value) in [
            ("bitmapPseudoMerge.test.pattern", "^refs/heads/"),
            ("bitmapPseudoMerge.test.threshold", "now"),
            ("bitmapPseudoMerge.test.stableThreshold", "now"),
            ("bitmapPseudoMerge.test.stableSize", "2"),
            ("pack.writeBitmapLookupTable", "true"),
        ] {
            git(root, &["config", key, value])?;
        }
        git(root, &["repack", "-adb"])?;
        let file = root.join(&packs(root, "bitmap")?[0]);
        let mut raw = fs::read(&file)?;
        assert_eq!(
            raw[7] & 0x30,
            0x30,
            "expected pseudo merges and lookup table"
        );
        bitmap_queries(root)?;
        let width = if hash == "sha1" { 20 } else { 32 };
        let objects =
            reference(root, &["rev-list", "--all", "--objects", "--count"])?.parse::<usize>()?;
        let entries = u32::from_be_bytes(raw[8..12].try_into()?) as usize;
        raw.truncate(raw.len() - width);
        let end = raw.len() - objects * 4 - entries * 16;
        raw[end - 8..end].fill(0xff);
        raw.extend(digest(&raw, width));
        replace(&file, &raw)?;
        assert!(!rgit(root, &["fsck", "--strict"])?.status.success());
    }
    Ok(())
}

// upstream=t5328
#[test]
fn timestamp_high_bits_and_corrected_date_overflow() -> Result {
    for hash in HASHES {
        let dir = repo(hash, "files")?;
        let root = dir.path();
        for time in [2_147_483_648u64, 8_589_934_599, 1_600_000_000] {
            let date = format!("@{time} +0000");
            let args = ["commit", "-qm", "dated", "--allow-empty"];
            success(
                git_command(root)
                    .env("GIT_COMMITTER_DATE", &date)
                    .env("GIT_AUTHOR_DATE", &date)
                    .args(args)
                    .output()?,
                &args,
            )?;
        }
        let args = ["commit-graph", "write", "--reachable"];
        git(root, &args)?;
        let path = root.join(".git/objects/info/commit-graph");
        let expected = fs::read(&path)?;
        assert!(expected.windows(4).any(|w| w == b"GDO2"));
        fs::rename(&path, root.join("reference.graph"))?;
        native(root, &args)?;
        assert_eq!(fs::read(path)?, expected);
        native(root, &["commit-graph", "verify"])?;
        same(root, &["rev-list", "--timestamp", "HEAD"])?;
        same(root, &["merge-base", "HEAD", "HEAD~2"])?;
        verify(root)?;
    }
    Ok(())
}

// upstream=t5331
#[test]
fn stdin_pack_selection_and_exclusions() -> Result {
    for hash in HASHES {
        let dir = two_packs(hash)?;
        let root = dir.path();
        let names = packs(root, "pack")?;
        let a = names[0]
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("pack")?;
        let b = names[1]
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("pack")?;
        for flag in ["--stdin", "--stdin-packs"] {
            let args = ["pack-objects", "--stdout", flag];
            assert_eq!(compare(root, &args, format!("{a}\n{b}\n").as_bytes())?, 9);
            assert!(compare(root, &args, format!("{a}\n^{b}\n").as_bytes())? < 9);
            reject(root, &args, b"pack-missing.pack\n")?;
        }
        reject(
            root,
            &["pack-objects", "--stdout", "--stdin-packs", "--revs"],
            b"HEAD\n",
        )?;
        commit(root, 3)?;
        assert_eq!(
            compare(
                root,
                &["pack-objects", "--stdout", "--revs", "--incremental"],
                b"HEAD\n"
            )?,
            4
        );
        verify(root)?;
    }
    Ok(())
}

// upstream=t5351
#[test]
fn large_blob_dry_run_then_unpack() -> Result {
    for hash in HASHES {
        let source = repo(hash, "files")?;
        let data = (0..2_097_169usize)
            .map(|i| (i.wrapping_mul(131) >> 3) as u8)
            .collect::<Vec<_>>();
        let args = ["hash-object", "-w", "--stdin"];
        let id = success(pipe(source.path(), false, &args, &data)?, &args)?;
        let args = ["pack-objects", "--stdout"];
        let pack = success(pipe(source.path(), false, &args, &id)?, &args)?;
        assert_eq!(inspect(source.path(), &pack)?.len(), 1);
        let id = std::str::from_utf8(&id)?.trim();
        for ours in [false, true] {
            let dir = tempdir()?;
            let root = dir.path();
            git(root, &["init", "--bare", "--object-format", hash])?;
            git(root, &["config", "core.bigFileThreshold", "1k"])?;
            for args in [&["unpack-objects", "-n"][..], &["unpack-objects", "-q"]] {
                success(pipe(root, ours, args, &pack)?, args)?;
                let out = git_command(root).args(["cat-file", "blob", id]).output()?;
                if args[1] == "-n" {
                    assert!(!out.status.success());
                } else {
                    assert!(out.status.success() && out.stdout == data);
                }
            }
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

fn state(root: &Path) -> Result<(String, String)> {
    verify(root)?;
    Ok((
        reference(root, &["show-ref", "--head"])?,
        reference(root, &["rev-list", "--all", "--objects"])?,
    ))
}

// upstream=t6500
#[test]
fn auto_gc_prune_aggressive_and_keep_largest() -> Result {
    for (hash, refs) in [("sha1", "files"), ("sha256", "reftable")] {
        let mut states = Vec::new();
        for ours in [false, true] {
            let dir = repo(hash, refs)?;
            let root = dir.path();
            git(root, &["config", "gc.auto", "0"])?;
            let args = ["gc", "--auto", "--no-detach"];
            success(pipe(root, ours, &args, b"")?, &args)?;
            assert!(packs(root, "pack")?.is_empty());
            git(root, &["repack", "-ad"])?;
            let kept = root.join(&packs(root, "pack")?[0]);
            let original = fs::read(&kept)?;
            commit(root, 2)?;
            // Put a genuinely unreferenced object beyond the expiry cutoff.
            let hash_args = ["hash-object", "-w", "--stdin"];
            let orphan = success(pipe(root, false, &hash_args, b"expired")?, &hash_args)?;
            let orphan = std::str::from_utf8(&orphan)?.trim();
            let loose = root
                .join(".git/objects")
                .join(&orphan[..2])
                .join(&orphan[2..]);
            assert!(loose.is_file());
            let args = [
                "gc",
                "--aggressive",
                "--prune=now",
                "--keep-largest-pack",
                "-q",
            ];
            success(pipe(root, ours, &args, b"")?, &args)?;
            assert!(!loose.exists());
            assert_eq!(fs::read(kept)?, original);
            assert_eq!(packs(root, "pack")?.len(), 2);
            assert!(reference(root, &["count-objects", "-v"])?.starts_with("count: 0\n"));
            // Cross the pack-count trigger with a foreground auto run.
            git(root, &["config", "gc.auto", "6700"])?;
            git(root, &["config", "gc.autoPackLimit", "1"])?;
            let args = ["gc", "--auto", "--no-detach"];
            success(pipe(root, ours, &args, b"")?, &args)?;
            assert_eq!(packs(root, "pack")?.len(), 1);
            states.push(state(root)?);
            let before = packs(root, "pack")?;
            reject(root, &["gc", "--prune=not-a-date"], b"")?;
            assert_eq!(packs(root, "pack")?, before);
        }
        assert_eq!(states[0], states[1]);
    }
    Ok(())
}

// upstream=t7900
#[test]
fn maintenance_tasks_retain_refs_and_reachability() -> Result {
    for (hash, refs) in [("sha256", "files"), ("sha1", "reftable")] {
        let mut states = Vec::new();
        for ours in [false, true] {
            let dir = repo(hash, refs)?;
            let root = dir.path();
            git(root, &["branch", "side"])?;
            git(root, &["repack", "-ad"])?;
            commit(root, 2)?;
            for tasks in [
                &["--task=loose-objects", "--task=pack-refs"][..],
                &["--task=incremental-repack", "--task=commit-graph"],
                &["--task=gc"],
            ] {
                let mut args = vec!["maintenance", "run", "--quiet", "--no-detach"];
                args.extend_from_slice(tasks);
                success(pipe(root, ours, &args, b"")?, &args)?;
                verify(root)?;
                match tasks[0] {
                    "--task=loose-objects" => assert_eq!(packs(root, "pack")?.len(), 2),
                    "--task=incremental-repack" => {
                        assert!(root.join(PACK).join("multi-pack-index").exists());
                        assert!(
                            root.join(".git/objects/info/commit-graphs/commit-graph-chain")
                                .exists()
                        );
                    }
                    _ => assert!(
                        reference(root, &["count-objects", "-v"])?.starts_with("count: 0\n")
                    ),
                }
            }
            states.push(state(root)?);
        }
        assert_eq!(states[0], states[1]);
    }
    Ok(())
}
