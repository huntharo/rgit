//! PWR-652. Independent fixtures derived from the clean-room suite catalog.
//! Run each mutation on separate repositories, then let Git decode both indexes.
use crate::support::{Result, git};
use crate::wave6_support::{Driver, run, success};
use std::{
    fs,
    path::Path,
    time::{Duration, SystemTime},
};
use tempfile::{TempDir, tempdir};

struct Pair(TempDir, TempDir);

impl Pair {
    fn new(hash: &str) -> Result<Self> {
        let pair = Self(tempdir()?, tempdir()?);
        pair.seed(&["init", "-b", "main", "--object-format", hash])?;
        pair.seed(&["config", "core.autocrlf", "false"])?;
        pair.seed(&["config", "gc.auto", "0"])?;
        Ok(pair)
    }

    fn roots(&self) -> [&Path; 2] {
        [self.0.path(), self.1.path()]
    }

    fn write(&self, path: &str, data: impl AsRef<[u8]>) -> Result {
        for root in self.roots() {
            let file = root.join(path);
            fs::create_dir_all(file.parent().ok_or("missing parent")?)?;
            fs::write(file, &data)?;
        }
        Ok(())
    }

    fn seed(&self, args: &[&str]) -> Result {
        for root in self.roots() {
            git(root, args)?;
        }
        Ok(())
    }

    fn commit(&self, subject: &str) -> Result {
        self.seed(&["add", "."])?;
        self.seed(&["commit", "-m", subject])
    }

    fn apply(&self, args: &[&str]) -> Result {
        git(self.0.path(), args)?;
        success(Driver::Rgit, self.1.path(), args, b"")?;
        Ok(())
    }

    fn compare(&self, args: &[&str], code: i32) -> Result {
        let want = run(Driver::Git, self.0.path(), args, b"")?;
        let got = run(Driver::Rgit, self.1.path(), args, b"")?;
        assert_eq!(want.status.code(), Some(code), "git {args:?} {want:?}");
        assert_eq!(got.status.code(), Some(code), "rgit {args:?} {got:?}");
        assert_eq!(got.stdout, want.stdout, "{args:?}");
        Ok(())
    }

    fn inspect(&self, args: &[&str]) -> Result {
        let [left, right] = self.roots();
        assert_eq!(
            git(right, args)?.stdout,
            git(left, args)?.stdout,
            "{args:?}"
        );
        Ok(())
    }

    fn index(&self) -> Result {
        self.inspect(&["ls-files", "-svz"])
    }
}

// upstream=t1004
#[test]
fn read_tree_worktree_transitions_and_conflicts() -> Result {
    let p = Pair::new("sha1")?;
    p.write("node", "leaf\n")?;
    p.write("shared", "start\n")?;
    p.commit("base")?;
    p.seed(&["checkout", "-b", "topic"])?;
    for root in p.roots() {
        fs::remove_file(root.join("node"))?;
    }
    p.write("node/child", "child\n")?;
    p.write("shared", "topic\n")?;
    p.commit("expand")?;
    p.seed(&["checkout", "main"])?;
    p.write("node", "dirty\n")?;
    for args in [
        &["read-tree", "-n", "-m", "-u", "main", "topic"][..],
        &["read-tree", "-m", "-u", "main", "topic"],
    ] {
        p.compare(args, 128)?;
        p.index()?;
        for root in p.roots() {
            assert_eq!(fs::read(root.join("node"))?, b"dirty\n");
            assert_eq!(fs::read(root.join("shared"))?, b"start\n");
        }
    }
    p.seed(&["checkout", "--", "node"])?;
    let index = p.1.path().join(".git/index");
    let before = fs::read(&index)?;
    p.apply(&["read-tree", "-n", "-m", "-u", "main", "topic"])?;
    assert_eq!(fs::read(index)?, before);
    assert_eq!(fs::read(p.1.path().join("node"))?, b"leaf\n");
    p.index()?;
    p.apply(&["read-tree", "-m", "-u", "main", "topic"])?;
    p.index()?;
    for root in p.roots() {
        assert_eq!(fs::read(root.join("node/child"))?, b"child\n");
    }
    p.write("node/local", "untracked")?;
    p.compare(&["read-tree", "-m", "-u", "topic", "main"], 128)?;
    p.index()?;
    for root in p.roots() {
        assert_eq!(fs::read(root.join("node/local"))?, b"untracked");
        fs::remove_file(root.join("node/local"))?;
    }
    p.apply(&["read-tree", "-m", "-u", "topic", "main"])?;
    p.write("shared", "ours\n")?;
    p.commit("ours")?;
    p.apply(&["read-tree", "-m", "-u", "HEAD^", "HEAD", "topic"])?;
    p.index()?;
    p.compare(&["ls-files", "-u"], 0)?;
    for root in p.roots() {
        assert_eq!(fs::read(root.join("shared"))?, b"ours\n");
        assert_eq!(
            git(root, &["ls-files", "-u"])?
                .stdout
                .iter()
                .filter(|&&c| c == b'\n')
                .count(),
            6
        );
        assert_eq!(fs::read(root.join("node"))?, b"leaf\n");
    }
    Ok(())
}

// upstream=t1050
#[test]
fn large_blob_threshold_and_pack_round_trip() -> Result {
    for hash in ["sha1", "sha256"] {
        let p = Pair::new(hash)?;
        p.seed(&["config", "core.bigFileThreshold", "64k"])?;
        for (file, size) in [("below", 65535), ("equal", 65536), ("above", 65537)] {
            let data = vec![b'x'; size];
            p.write(file, &data)?;
            assert_eq!(
                success(Driver::Rgit, p.1.path(), &["hash-object", "--stdin"], &data)?,
                success(Driver::Git, p.0.path(), &["hash-object", "--stdin"], &data)?
            );
        }
        let mut x = 47_u32;
        let noise = (0..196_613)
            .map(|_| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                (x >> 24) as u8
            })
            .collect::<Vec<_>>();
        p.write("noise", &noise)?;
        p.apply(&["add", "."])?;
        p.index()?;
        // Verify both the packed offsets and which side owns the equality case.
        for root in p.roots() {
            let counts = String::from_utf8(git(root, &["count-objects", "-v"])?.stdout)?;
            assert!(counts.lines().any(|s| s == "in-pack: 2"), "{counts}");
            for (file, loose) in [
                ("below", true),
                ("equal", true),
                ("above", false),
                ("noise", false),
            ] {
                let id = String::from_utf8(git(root, &["rev-parse", &format!(":{file}")])?.stdout)?;
                assert_eq!(
                    root.join(".git/objects")
                        .join(&id[..2])
                        .join(&id.trim()[2..])
                        .is_file(),
                    loose
                );
            }
            assert_eq!(git(root, &["show", ":noise"])?.stdout, noise);
        }
        p.compare(&["diff", "--cached", "--numstat"], 0)?;
        p.seed(&["commit", "-m", "sizes"])?;
        p.apply(&["repack", "-ad"])?;
        for file in ["below", "equal", "above"] {
            p.compare(&["cat-file", "blob", &format!("HEAD:{file}")], 0)?;
        }
        for root in p.roots() {
            fs::remove_file(root.join("above"))?;
        }
        p.apply(&["checkout", "--", "above"])?;
        for root in p.roots() {
            assert_eq!(fs::read(root.join("above"))?, vec![b'x'; 65537]);
            let mut idx_count = 0usize;
            for entry in fs::read_dir(root.join(".git/objects/pack"))? {
                let path = entry?.path();
                if path.extension().is_some_and(|ext| ext == "idx") {
                    git(
                        root,
                        &["verify-pack", "-v", path.to_str().ok_or("idx path")?],
                    )?;
                    idx_count += 1;
                }
            }
            assert!(idx_count >= 1, "expected at least one pack index");
            // Upstream C Git `fsck` has an off-by-one boundary bug where any non-delta
            // packed blob whose exact uncompressed size equals `core.bigFileThreshold`
            // (here `equal` = 65536 == `64k`, reproducible with pure C Git on a lone
            // 64 KiB blob or `git repack -adf --depth=0`) is falsely reported corrupt.
            // Override `core.bigFileThreshold` for C Git's `fsck --strict`, and also
            // run `rgit fsck --strict` with the configured `64k` threshold intact.
            git(
                root,
                &["-c", "core.bigFileThreshold=512m", "fsck", "--strict"],
            )?;
            success(Driver::Rgit, root, &["fsck", "--strict"], b"")?;
        }
    }
    Ok(())
}

// upstream=t1060
#[test]
fn damaged_blob_cannot_be_read_or_checked_out() -> Result {
    for packed in [false, true] {
        let p = Pair::new("sha1")?;
        p.write("data", "verifiable payload\n")?;
        p.commit("payload")?;
        if packed {
            p.seed(&["repack", "-ad"])?;
        }
        for root in p.roots() {
            let id = String::from_utf8(git(root, &["rev-parse", "HEAD:data"])?.stdout)?;
            let objects = root.join(".git/objects");
            let (path, offset) = if packed {
                let pack = fs::read_dir(objects.join("pack"))?
                    .filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .find(|p| p.extension().is_some_and(|ext| ext == "pack"))
                    .ok_or("missing pack")?;
                let listing = git(
                    root,
                    &[
                        "verify-pack",
                        "-v",
                        pack.with_extension("idx")
                            .to_str()
                            .ok_or("unrepresentable pack path")?,
                    ],
                )?;
                let listing = String::from_utf8(listing.stdout)?;
                let line = listing
                    .lines()
                    .find(|line| line.starts_with(id.trim()))
                    .ok_or("blob missing from pack")?;
                let start = line
                    .split_whitespace()
                    .nth(4)
                    .ok_or("missing pack offset")?
                    .parse::<usize>()?;
                (pack, start + 4)
            } else {
                (objects.join(&id[..2]).join(&id.trim()[2..]), 3)
            };
            let mut bytes = fs::read(&path)?;
            bytes[offset] ^= 0x40;
            #[cfg(windows)]
            {
                let mut permissions = fs::metadata(&path)?.permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                permissions.set_readonly(false);
                fs::set_permissions(&path, permissions)?;
            }
            fs::remove_file(&path)?;
            fs::write(path, bytes)?;
            fs::remove_file(root.join("data"))?;
            let driver = if root == p.0.path() {
                Driver::Git
            } else {
                Driver::Rgit
            };
            let before = fs::read(root.join(".git/index"))?;
            for args in [
                &["cat-file", "-p", id.trim()][..],
                &["read-tree", "--reset", "-u", "HEAD"],
            ] {
                let out = run(driver, root, args, b"")?;
                assert!(
                    matches!(out.status.code(), Some(1..=255)),
                    "{driver:?} {args:?} {out:?}"
                );
                assert!(out.stdout.is_empty());
                // Git may create a placeholder before discovering corruption.
                // rgit validates the blob before worktree publication.
                if matches!(driver, Driver::Rgit) {
                    assert!(!root.join("data").exists());
                }
                assert_eq!(fs::read(root.join(".git/index"))?, before);
                assert!(!root.join(".git/index.lock").exists());
            }
        }
    }
    Ok(())
}

// upstream=t1092
#[test]
fn sparse_command_sequence_preserves_the_excluded_tree() -> Result {
    for cone in [true, false] {
        let p = Pair::new("sha1")?;
        p.write("visible/item", "needle here\n")?;
        p.write("hidden/item", "needle there\n")?;
        p.commit("base")?;
        p.seed(&["checkout", "-b", "topic"])?;
        p.write("hidden/item", "needle changed\n")?;
        p.commit("hidden change")?;
        p.seed(&["checkout", "main"])?;
        if cone {
            p.apply(&[
                "sparse-checkout",
                "set",
                "--cone",
                "--sparse-index",
                "visible",
            ])?;
        } else {
            p.apply(&["sparse-checkout", "set", "--no-cone", "/visible/"])?;
        }
        p.inspect(&["ls-files", "--sparse", "-t"])?;
        p.compare(&["grep", "needle"], 0)?;
        p.compare(&["grep", "--cached", "needle"], 0)?;
        p.compare(&["blame", "--porcelain", "visible/item"], 0)?;
        p.write("visible/item", "edited\n")?;
        p.compare(&["status", "--porcelain"], 0)?;
        p.compare(&["diff", "--name-status"], 0)?;
        p.apply(&["stash", "push", "-m", "pending"])?;
        p.inspect(&["rev-parse", "stash^{tree}"])?;
        p.index()?;
        p.apply(&["stash", "pop"])?;
        p.apply(&["add", "visible/item"])?;
        p.compare(&["diff", "--cached", "--name-status"], 0)?;
        p.apply(&["commit", "-m", "visible change"])?;
        p.inspect(&["rev-parse", "HEAD"])?;
        p.apply(&["checkout", "topic"])?;
        p.apply(&["rebase", "main"])?;
        p.inspect(&["rev-parse", "HEAD^{tree}"])?;
        p.apply(&["checkout", "main"])?;
        p.apply(&["merge", "--ff-only", "topic"])?;
        p.index()?;
        p.compare(&["grep", "--cached", "needle"], 0)?;
        p.write("visible/item", "discard\n")?;
        p.apply(&["reset", "--hard", "HEAD"])?;
        p.apply(&["sparse-checkout", "reapply"])?;
        p.inspect(&["ls-files", "--sparse", "-t"])?;
        p.compare(&["status", "--porcelain"], 0)?;
        for root in p.roots() {
            assert!(!root.join("hidden/item").exists());
            assert_eq!(fs::read(root.join("visible/item"))?, b"edited\n");
            assert_eq!(
                git(root, &["show", "HEAD:hidden/item"])?.stdout,
                b"needle changed\n"
            );
        }
    }
    Ok(())
}

// upstream=t1600
#[test]
fn on_disk_version_and_optional_checksum() -> Result {
    for (hash, width) in [("sha1", 20), ("sha256", 32)] {
        for (version, skip) in [("2", true), ("3", false), ("4", true)] {
            let p = Pair::new(hash)?;
            p.seed(&["config", "index.version", version])?;
            p.compare(&["update-index", "--show-index-version"], 0)?;
            p.seed(&[
                "config",
                "index.skipHash",
                if skip { "true" } else { "false" },
            ])?;
            p.write("dir/first", "first")?;
            p.write("dir/final", "final")?;
            for args in [
                &["add", "."][..],
                &["update-index", "--skip-worktree", "dir/first"],
                &["update-index", "--no-skip-worktree", "dir/first"],
                &["update-index", "--index-version", "4"],
                &["update-index", "--index-version", "3"],
            ] {
                p.apply(args)?;
                p.index()?;
                p.compare(&["update-index", "--show-index-version"], 0)?;
                for root in p.roots() {
                    let bytes = fs::read(root.join(".git/index"))?;
                    assert_eq!(
                        bytes[bytes.len() - width..].iter().all(|&b| b == 0),
                        skip,
                        "{root:?} {args:?}"
                    );
                }
            }
        }
    }
    Ok(())
}

// upstream=t1700
#[test]
fn split_delta_survives_gc_and_repack() -> Result {
    for hash in ["sha1", "sha256"] {
        let p = Pair::new(hash)?;
        p.seed(&["config", "splitIndex.maxPercentChange", "100"])?;
        p.write("keep", "kept")?;
        p.write("drop", "drop")?;
        p.write("replace", "old")?;
        p.commit("base")?;
        p.seed(&["update-index", "--split-index"])?;
        p.write("replace", "new")?;
        p.write("added", "extra")?;
        for args in [
            &["update-index", "--add", "replace", "added"][..],
            &["update-index", "--force-remove", "drop"],
            &["repack", "-ad"],
            &["gc", "--quiet"],
            &["update-index", "--split-index"],
        ] {
            p.apply(args)?;
            p.index()?;
            p.compare(&["ls-files", "--stage"], 0)?;
            for root in p.roots() {
                let shared =
                    String::from_utf8(git(root, &["rev-parse", "--shared-index-path"])?.stdout)?;
                assert!(
                    !shared.trim().is_empty() && root.join(shared.trim()).is_file(),
                    "{args:?}"
                );
                assert_eq!(
                    success(
                        Driver::Rgit,
                        root,
                        &["rev-parse", "--shared-index-path"],
                        b""
                    )?,
                    shared.as_bytes()
                );
            }
        }
        p.apply(&["update-index", "--no-split-index"])?;
        p.index()?;
        p.compare(&["rev-parse", "--shared-index-path"], 0)?;
        p.compare(&["write-tree"], 0)?;
    }
    Ok(())
}

// upstream=t2105
#[test]
fn gitfile_stages_nested_head_as_gitlink() -> Result {
    for relative in [false, true] {
        let p = Pair::new("sha1")?;
        for root in p.roots() {
            let module = root.join(".git/modules/child");
            fs::create_dir_all(module.parent().ok_or("missing modules directory")?)?;
            git(
                root,
                &[
                    "init",
                    "-b",
                    "main",
                    "--separate-git-dir",
                    module.to_str().ok_or("unrepresentable module path")?,
                    "child",
                ],
            )?;
            if relative {
                fs::write(root.join("child/.git"), "gitdir: ../.git/modules/child\n")?;
            }
            git(
                &root.join("child"),
                &["commit", "--allow-empty", "-m", "first"],
            )?;
        }
        p.apply(&["update-index", "--add", "--", "child"])?;
        p.index()?;
        for root in p.roots() {
            let head = String::from_utf8(git(&root.join("child"), &["rev-parse", "HEAD"])?.stdout)?;
            assert_eq!(
                git(root, &["ls-files", "-s"])?.stdout,
                format!("160000 {} 0\tchild\n", head.trim()).as_bytes()
            );
            git(
                &root.join("child"),
                &["commit", "--allow-empty", "-m", "second"],
            )?;
        }
        p.apply(&["update-index", "--", "child"])?;
        p.index()?;
    }
    Ok(())
}

// upstream=t2108
#[test]
fn racy_refresh_smudges_dirty_entries() -> Result {
    for refresh in ["--refresh", "--really-refresh"] {
        let p = Pair::new("sha1")?;
        p.seed(&["config", "core.trustctime", "false"])?;
        p.write("changed", "old")?;
        p.write("other", "stable")?;
        let then = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        for root in p.roots() {
            fs::OpenOptions::new()
                .write(true)
                .open(root.join("changed"))?
                .set_modified(then)?;
        }
        p.commit("initial")?;
        p.write("changed", "new")?;
        for root in p.roots() {
            for path in ["changed", ".git/index"] {
                fs::OpenOptions::new()
                    .write(true)
                    .open(root.join(path))?
                    .set_modified(then)?;
            }
            fs::OpenOptions::new()
                .write(true)
                .open(root.join("other"))?
                .set_modified(then + Duration::from_secs(5))?;
        }
        p.compare(&["update-index", refresh], 1)?;
        p.index()?;
        for root in p.roots() {
            let index = fs::read(root.join(".git/index"))?;
            assert_eq!(&index[48..52], &[0; 4], "{root:?} dirty cached size");
            assert_eq!(git(root, &["diff", "--name-only"])?.stdout, b"changed\n");
        }
        p.write("changed", "old")?;
        p.compare(&["update-index", "--refresh"], 0)?;
        p.seed(&["update-index", "--assume-unchanged", "other"])?;
        p.write("other", "different")?;
        p.compare(&["update-index", "--refresh"], 0)?;
        p.compare(&["update-index", "--really-refresh"], 1)?;
        p.index()?;
    }
    Ok(())
}

// upstream=t1050
#[cfg(debug_assertions)]
#[test]
fn large_pack_is_durable_before_index_publication() -> Result {
    let p = Pair::new("sha1")?;
    p.seed(&["config", "core.bigFileThreshold", "1k"])?;
    p.write("small", "before")?;
    p.commit("before")?;
    p.write("large", vec![b'z'; 131_073])?;
    let root = p.1.path();
    let before = fs::read(root.join(".git/index"))?;
    for point in ["transport.pack-before-index", "add.objects-written"] {
        let failed = crate::wave6_support::command(Driver::Rgit, root)
            .args(["add", "large"])
            .env("RGIT_FAILPOINT", format!("{point}:error"))
            .output()?;
        crate::lifecycle_support::crash::expect_injected(&failed, point)?;
        assert_eq!(fs::read(root.join(".git/index"))?, before);
        assert!(!root.join(".git/index.lock").exists());
        if point == "transport.pack-before-index" {
            assert!(
                fs::read_dir(root.join(".git/objects/pack"))?
                    .next()
                    .is_none()
            );
        }
    }
    let id = String::from_utf8(git(root, &["hash-object", "large"])?.stdout)?;
    git(root, &["cat-file", "-e", id.trim()])?;
    p.apply(&["add", "large"])?;
    p.index()?;
    p.seed(&["fsck", "--strict"])?;
    Ok(())
}
