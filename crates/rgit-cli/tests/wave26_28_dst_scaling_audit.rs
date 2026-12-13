//! PWR-616. Model the durable state through fresh processes and C Git.
#[cfg(debug_assertions)]
use crate::support::git_command;
use crate::support::{Result, git, rgit};
use std::{fs, path::Path, process::Output};

fn init(root: &Path, hash: &str, backend: &str) -> Result {
    git(
        root,
        &[
            "init",
            "-q",
            "-b",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            backend,
        ],
    )?;
    git(root, &["config", "core.autocrlf", "false"])?;
    git(root, &["config", "maintenance.auto", "false"])?;
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    fs::write(root.join("tracked"), b"old\n")?;
    commit(root, "base")
}

fn commit(root: &Path, label: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", label])?;
    Ok(())
}

fn ok(out: Output) -> Result<Vec<u8>> {
    assert!(out.status.success(), "{out:?}");
    Ok(out.stdout)
}

#[test]
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn recovery_does_not_claim_user_files_with_a_digest_suffix() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root, "sha1", "files")?;
    let user = root.join("user");
    for prefix in ["notes", "123-7-abc"] {
        fs::write(&user, prefix)?;
        let id = String::from_utf8(git(root, &["hash-object", "user"])?.stdout)?;
        let path = root.join(format!(".rgit-reshare-{prefix}-{}", id.trim()));
        fs::rename(&user, &path)?;
        if prefix == "123-7-abc" {
            commit(root, "tracked lookalike")?;
        }
        ok(rgit(root, &["worktree", "reshare"])?)?;
        assert_eq!(fs::read(&path)?, prefix.as_bytes(), "{path:?}");
    }
    // Even the current spelling with this inode and digest is not a
    // recovery candidate when no tracked peer has the other identity.
    use std::os::unix::fs::MetadataExt;

    fs::write(&user, b"only copy")?;
    let id = String::from_utf8(git(root, &["hash-object", "user"])?.stdout)?;
    let forged = root.join(format!(
        ".rgit-reshare-v2-{:x}-0-{}",
        fs::metadata(&user)?.ino(),
        id.trim()
    ));
    fs::rename(user, &forged)?;
    ok(rgit(root, &["worktree", "reshare"])?)?;
    assert_eq!(fs::read(forged)?, b"only copy");
    Ok(())
}

#[test]
fn three_way_check_preserves_index_and_worktree() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root, "sha1", "files")?;
    fs::write(root.join("tracked"), b"pending\n")?;
    fs::write(
        root.join(".git/change.patch"),
        git(root, &["diff", "--full-index"])?.stdout,
    )?;
    git(root, &["restore", "tracked"])?;
    let index = fs::read(root.join(".git/index"))?;
    for cached in [false, true] {
        let mut args = vec!["apply", "--3way", "--check"];
        if cached {
            args.push("--cached");
        }
        args.push(".git/change.patch");
        ok(rgit(root, &args)?)?;
        assert_eq!(fs::read(root.join(".git/index"))?, index);
        assert_eq!(fs::read(root.join("tracked"))?, b"old\n");
    }
    Ok(())
}

#[cfg(debug_assertions)]
use crate::checkout_index_refs_geometric::{make_pack, native, stream};

#[cfg(debug_assertions)]
mod scaling {
    use super::*;
    use std::collections::BTreeMap;

    // Five digit decimal lines selected by SHA-1 first byte 01. Growing both
    // the patch count and this fanout makes a scan per patch quadratic.
    const LINES: [usize; 80] = [
        40, 998, 1217, 1326, 1486, 1496, 1636, 1679, 2517, 2669, 2703, 3257, 4097, 4265, 4805,
        5138, 5180, 5472, 6009, 6878, 7327, 8039, 8312, 8492, 8530, 8799, 9347, 9397, 10521, 10543,
        10753, 11077, 11116, 11269, 11373, 11386, 12211, 12473, 12615, 12659, 12694, 12740, 13263,
        13462, 13471, 13847, 13903, 14333, 14344, 14357, 14550, 14831, 15066, 15347, 16067, 16127,
        16149, 16616, 16722, 16892, 17222, 17389, 18098, 18324, 18748, 18752, 19242, 19629, 19753,
        20375, 21004, 21239, 21664, 21911, 21960, 22205, 22390, 22504, 22546, 22667,
    ];

    #[derive(Default)]
    struct Budget(BTreeMap<&'static str, Vec<[usize; 3]>>);

    impl Budget {
        fn measure(&mut self, root: &Path, args: &[&'static str], n: usize) -> Result<Vec<u8>> {
            let out = native(root)
                .args(args)
                .env("RGIT_TEST_COUNT_IO", "1")
                .output()?;
            let mut counts = [0; 3];
            for line in std::str::from_utf8(&out.stderr)?.lines() {
                if let Some(row) = line.strip_prefix("rgit-test-io ") {
                    let (op, value) = row.split_once(' ').ok_or("missing IO weight")?;
                    let kind = match op {
                        "scan" => 0,
                        "open_read" => 1,
                        "lstat" | "sub" | "create_new" => 2,
                        _ => return Err(row.to_string().into()),
                    };
                    counts[kind] += value.parse::<usize>()?;
                }
            }
            let bytes = ok(out)?;
            assert!(
                counts[1] >= n,
                "{args:?} missing object or ref reads {counts:?}"
            );
            self.0.entry(args[0]).or_default().push(counts);
            Ok(bytes)
        }

        fn check(&self) {
            for (command, rows) in &self.0 {
                eprintln!(
                    "{command} [directory entries + scans, file opens, metadata + creates] {rows:?}"
                );
                for i in 0..3 {
                    let [a, b, c, d] = [rows[0][i], rows[1][i], rows[2][i], rows[3][i]];
                    assert!(
                        a > 0 && b <= 3 * a && c <= 3 * b && c <= 6 * a && d <= 15 * a,
                        "{command} metric {i} at 8/16/32/80: {rows:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn anchored_work_grows_subquadratically() -> Result {
        let mut budget = Budget::default();
        for n in [8, 16, 32, 80] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path().join("main");
            fs::create_dir(&root)?;
            let root = root.as_path();
            init(root, "sha1", "files")?;
            for line in &LINES[..n] {
                fs::write(root.join(format!("data-{line:05}")), format!("{line:05}\n"))?;
            }
            commit(root, "preimages")?;
            assert!(fs::read_dir(root.join(".git/objects/01"))?.count() >= n);
            let head = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
            let updates = (0..n)
                .map(|i| format!("create refs/heads/topic-{i:04} {head}"))
                .collect::<String>();
            ok(stream(
                git_command(root),
                &["update-ref", "--stdin"],
                updates.as_bytes(),
            )?)?;
            budget.measure(root, &["refs", "verify", "--strict"], n)?;
            for line in &LINES[..n] {
                fs::remove_file(root.join(format!("data-{line:05}")))?;
            }
            budget.measure(root, &["checkout-index", "-a"], n)?;
            if cfg!(any(target_os = "macos", target_os = "linux")) {
                git(root, &["worktree", "add", "--detach", "../linked", "HEAD"])?;
                let report = budget.measure(root, &["worktree", "reshare", "--dry-run"], n)?;
                assert!(
                    String::from_utf8(report)?.contains(&format!("would reshare {} files", n + 1))
                );
            } else {
                eprintln!("SKIP reshare is unsupported on this platform");
            }
            for line in &LINES[..n] {
                let path = root.join(format!("data-{line:05}"));
                assert_eq!(fs::read(&path)?, format!("{line:05}\n").as_bytes());
                fs::write(&path, format!("new-{line:05}\n"))?;
            }
            fs::write(
                root.join(".git/scale.patch"),
                git(root, &["diff", "--abbrev=10"])?.stdout,
            )?;
            git(root, &["restore", "."])?;
            budget.measure(root, &["apply", "--3way", ".git/scale.patch"], n)?;
            assert_eq!(
                git(root, &["diff", "--cached", "--name-only", "-z"])?
                    .stdout
                    .split_inclusive(|b| *b == 0)
                    .count(),
                n
            );

            // Force an actual geometric roll-up of n equal one-object packs.
            let ids = String::from_utf8(git(root, &["ls-files", "-s", "--", "data-*"])?.stdout)?;
            assert_eq!(ids.lines().count(), n);
            for row in ids.lines() {
                let id = row.split_ascii_whitespace().nth(1).ok_or("missing oid")?;
                ok(stream(
                    git_command(root),
                    &["pack-objects", ".git/objects/pack/pack"],
                    format!("{id}\n").as_bytes(),
                )?)?;
            }
            git(root, &["prune-packed"])?;
            budget.measure(root, &["repack", "--geometric=2", "-d", "--write-midx"], n)?;
            git(root, &["multi-pack-index", "verify"])?;
            assert_eq!(
                fs::read_dir(root.join(".git/objects/pack"))?
                    .flatten()
                    .filter(|e| e.path().extension().is_some_and(|x| x == "idx"))
                    .count(),
                1
            );
        }
        budget.check();
        Ok(())
    }
}

#[cfg(all(debug_assertions, any(target_os = "linux", target_os = "macos")))]
mod cow {
    use super::*;
    use crate::{
        cow_reflink_worktree::{Probe, payload},
        lifecycle_support::crash::{Paused, expect_abort},
    };
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    #[test]
    fn seeded_checkout_shares_only_eligible_donors() -> Result {
        for (seed, hash, backend) in [(616, "sha1", "files"), (617, "sha256", "reftable")] {
            let tmp = tempfile::tempdir()?;
            let probe = Probe::new(tmp.path());
            let root = tmp.path().join("main");
            fs::create_dir(&root)?;
            init(&root, hash, backend)?;
            git(&root, &["tag", "base"])?;
            let linked = tmp.path().join("linked");
            let names = ["dirty", "untracked", "link", "readonly", "crlf", "filtered"];
            for (i, name) in names.iter().enumerate() {
                let dir = root.join(name);
                fs::create_dir(&dir)?;
                if i == 4 {
                    fs::write(dir.join(".gitattributes"), b"data text eol=crlf\n")?;
                    fs::write(dir.join("data"), "original line\n".repeat(5000))?;
                } else {
                    fs::write(dir.join("data"), payload(seed + i as u64, 65536))?;
                }
            }
            commit(&root, "files")?;
            git(&root, &["tag", "full"])?;
            git(
                &root,
                &["worktree", "add", "-q", "--detach", "../linked", "HEAD"],
            )?;
            git(&root, &["reset", "--hard", "base"])?;
            let oracle = names
                .iter()
                .map(|name| fs::read(linked.join(name).join("data")))
                .collect::<std::io::Result<Vec<_>>>()?;
            assert!(oracle[4].ends_with(b"\r\n"));
            let mut dirty = oracle[0].clone();
            dirty[seed as usize % 65536] ^= 0x40;
            fs::write(linked.join("dirty/data"), &dirty)?;
            git(&linked, &["rm", "--cached", "untracked/data"])?;
            fs::remove_file(linked.join("link/data"))?;
            symlink("../dirty/data", linked.join("link/data"))?;
            fs::set_permissions(
                linked.join("readonly/data"),
                fs::Permissions::from_mode(0o444),
            )?;
            fs::write(linked.join("crlf/.gitattributes"), b"data -text\n")?;
            fs::write(
                linked.join("filtered/.gitattributes"),
                b"data filter=unconfigured\n",
            )?;
            ok(native(&root).args(["reset", "--hard", "full"]).output()?)?;
            for (i, name) in names.iter().enumerate() {
                let donor = linked.join(name).join("data");
                let target = root.join(name).join("data");
                assert_eq!(fs::read(&target)?, oracle[i], "seed {seed}, {name}");
                assert_eq!(
                    fs::read(&donor)?,
                    if i == 0 || i == 2 { &dirty } else { &oracle[i] }.as_slice()
                );
                if i != 2 {
                    // Changing the donor's conversion rules left the CRLF
                    // and filtered files byte-identical to the oracle.
                    let eligible = matches!(*name, "readonly" | "crlf" | "filtered");
                    probe.assert_sharing(&donor, &target, eligible);
                }
            }
            assert!(linked.join("link/data").is_symlink());
            assert_eq!(
                fs::metadata(linked.join("readonly/data"))?.mode() & 0o777,
                0o444
            );
        }
        Ok(())
    }

    #[test]
    fn every_reshare_cut_preserves_dirty_and_untracked_bytes() -> Result {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let probe = Probe::new(root);
        if !probe.cow {
            return Ok(());
        }
        init(root, "sha256", "files")?;
        git(root, &["config", "rgit.apfsGenCache", "never"])?;
        let bytes = payload(616, 65536);
        for name in ["a", "b", "dirty"] {
            fs::write(root.join(name), &bytes)?;
        }
        commit(root, "duplicates")?;
        let dirty = payload(617, 65536);
        fs::write(root.join("dirty"), &dirty)?;
        fs::write(root.join("untracked"), &bytes)?;
        symlink("dirty", root.join("alias"))?;
        let dirty_inode = fs::metadata(root.join("dirty"))?.ino();
        let untracked_inode = fs::metadata(root.join("untracked"))?.ino();
        let args = ["worktree", "reshare"];
        for cut in [
            "lock.acquired",
            "worktree.reshare.before-clone",
            "worktree.reshare.before-exchange",
            "worktree.reshare.after-exchange",
            "worktree.reshare.before-ledger",
            "lock.before-rename",
            "lock.renamed-unverified",
            "lock.after-rename",
        ] {
            fs::write(root.join("b"), &bytes)?;
            let lock = root.join(".git/rgit-cow-ledger.lock");
            expect_abort(
                &native(root)
                    .args(args)
                    .env("RGIT_FAILPOINT", cut)
                    .output()?,
                cut,
            )?;
            assert_eq!(
                lock.exists(),
                !matches!(cut, "lock.renamed-unverified" | "lock.after-rename"),
                "{cut}"
            );
            if lock.exists() {
                let held = fs::read(&lock)?;
                assert!(!rgit(root, &args)?.status.success());
                assert_eq!(fs::read(&lock)?, held);
                fs::remove_file(lock)?;
            }
            for retry in [false, true] {
                if retry {
                    ok(rgit(root, &args)?)?;
                }
                for name in ["a", "b", "untracked"] {
                    assert_eq!(fs::read(root.join(name))?, bytes, "{name} {cut}");
                }
                assert_eq!(fs::read(root.join("dirty"))?, dirty);
                assert_eq!(fs::metadata(root.join("dirty"))?.ino(), dirty_inode);
                assert_eq!(fs::metadata(root.join("untracked"))?.ino(), untracked_inode);
                assert_eq!(fs::read_link(root.join("alias"))?, Path::new("dirty"));
            }
            probe.assert_sharing(&root.join("a"), &root.join("b"), true);
            assert!(!fs::read_dir(root)?.flatten().any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".rgit-reshare-")
            }));
        }
        Ok(())
    }

    #[test]
    fn worktree_add_crashes_do_not_publish_dirty_donor_bytes() -> Result {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("source");
        fs::create_dir(&root)?;
        if !Probe::new(&root).cow {
            return Ok(());
        }
        init(&root, "sha1", "files")?;
        let clean = payload(626, 65536);
        fs::write(root.join("file"), &clean)?;
        commit(&root, "donor")?;
        let dirty = payload(627, 65536);
        fs::write(root.join("file"), &dirty)?;
        let index = fs::read(root.join(".git/index"))?;
        for (i, cut) in [
            "lock.acquired",
            "worktree.before-materialize",
            "cow.before-clone",
            "checkout.before-leaf",
            "checkout.after-leaf",
            "lock.before-rename",
            "lock.renamed-unverified",
            "lock.after-rename",
            "worktree.before-publish",
            "worktree.after-admin",
        ]
        .iter()
        .enumerate()
        {
            let dest = format!("../copy-{i}");
            let args = ["worktree", "add", "--detach", &dest, "HEAD"];
            super::recovery::crash(&root, &args, cut)?;
            assert!(!root.join(&dest).exists(), "{cut}");
            assert_eq!(fs::read(root.join("file"))?, dirty);
            assert_eq!(fs::read(root.join(".git/index"))?, index);
            // An interrupted registration may be public. Retry at a fresh
            // name without consuming or cleaning another process's stage.
        }
        ok(native(&root)
            .args(["worktree", "add", "--detach", "../final", "HEAD"])
            .output()?)?;
        assert_eq!(fs::read(tmp.path().join("final/file"))?, clean);
        assert_eq!(fs::read(root.join("file"))?, dirty);
        Ok(())
    }

    #[test]
    fn changed_clone_is_not_published_over_the_target() -> Result {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        if !Probe::new(root).cow {
            return Ok(());
        }
        init(root, "sha1", "files")?;
        fs::write(root.join("twin"), b"old\n")?;
        commit(root, "duplicate")?;
        let paused = Paused::spawn(
            native(root).args(["worktree", "reshare"]),
            "worktree.reshare.before-exchange",
        )?;
        let private = fs::read_dir(root)?
            .flatten()
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".rgit-reshare-")
            })
            .ok_or("missing clone")?
            .path();
        fs::write(&private, b"new\n")?;
        ok(paused.release()?)?;
        assert_eq!(fs::read(root.join("twin"))?, b"old\n");
        assert_eq!(fs::read(&private)?, b"new\n");
        Ok(())
    }

    #[test]
    fn concurrent_edits_to_both_names_survive_exchange_rollback() -> Result {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        if !Probe::new(root).cow {
            return Ok(());
        }
        init(root, "sha1", "files")?;
        fs::write(root.join("twin"), b"old\n")?;
        commit(root, "duplicate")?;
        let paused = Paused::spawn(
            native(root).args(["worktree", "reshare"]),
            "worktree.reshare.after-exchange",
        )?;
        let private = fs::read_dir(root)?
            .flatten()
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".rgit-reshare-")
            })
            .ok_or("missing displaced inode")?
            .path();
        fs::write(&private, b"displaced edit")?;
        fs::write(root.join("twin"), b"published edit")?;
        ok(paused.release()?)?;
        ok(rgit(root, &["worktree", "reshare"])?)?;
        let mut images = [fs::read(&private)?, fs::read(root.join("twin"))?];
        images.sort();
        assert_eq!(
            images,
            [b"displaced edit".to_vec(), b"published edit".to_vec()]
        );
        Ok(())
    }
}

#[cfg(debug_assertions)]
mod recovery {
    use super::*;
    use crate::lifecycle_support::crash::expect_abort;
    use std::{collections::BTreeMap, path::PathBuf};

    fn locks(dir: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
        let mut map = BTreeMap::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                map.extend(locks(&entry.path())?);
            } else if entry.path().extension().is_some_and(|s| s == "lock") {
                map.insert(entry.path(), fs::read(entry.path())?);
            }
        }
        Ok(map)
    }

    // Disposable single-writer fixture. Only the operator can remove a dead
    // child's locks. Never include any pre-existing lock in that set.
    pub(super) fn crash(root: &Path, args: &[&str], cut: &str) -> Result {
        let dir = root.join(".git");
        let foreign = dir.join("audit.lock");
        fs::write(&foreign, b"another writer")?;
        let before = locks(&dir)?;
        expect_abort(
            &native(root)
                .args(args)
                .env("RGIT_FAILPOINT", cut)
                .output()?,
            cut,
        )?;
        let after = locks(&dir)?;
        for (path, bytes) in &before {
            assert_eq!(after.get(path), Some(bytes), "{cut} {path:?}");
        }
        for path in after.keys().filter(|p| !before.contains_key(*p)) {
            crate::checkout_index_refs_geometric::remove_fixture_file(path)?;
        }
        assert_eq!(locks(&dir)?, before);
        if args.starts_with(&["worktree", "add"]) {
            // C Git examines HEAD even in a private registration. Preserve
            // the dead writer's unpublished stage outside the registry for
            // manual inspection before asking Git to validate published refs.
            let registry = dir.join("worktrees");
            if registry.exists() {
                for stage in fs::read_dir(registry)? {
                    let stage = stage?;
                    if stage.file_name().to_string_lossy().starts_with(".rgit-wt-") {
                        fs::rename(stage.path(), dir.join(stage.file_name()))?;
                    }
                }
            }
        }
        git(root, &["fsck", "--strict", "--no-dangling"])?;
        Ok(())
    }

    const MATRIX: [(&str, &str); 4] = [
        ("sha1", "files"),
        ("sha256", "files"),
        ("sha1", "reftable"),
        ("sha256", "reftable"),
    ];

    #[test]
    fn index_ref_and_pack_crashes_preserve_the_published_snapshot() -> Result {
        for (hash, backend) in MATRIX {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            init(root, hash, backend)?;
            let index = fs::read(root.join(".git/index"))?;
            let checkout = ["checkout-index", "-au"];
            fs::remove_file(root.join("tracked"))?;
            crash(root, &checkout, "checkout-index.worktree-published")?;
            assert_eq!(fs::read(root.join("tracked"))?, b"old\n");
            assert_eq!(fs::read(root.join(".git/index"))?, index);
            ok(rgit(root, &checkout)?)?;

            let head = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
            let edit = ["refs", "update", "refs/heads/topic", head.trim()];
            crash(root, &edit, "update-ref.prepared")?;
            assert!(
                git(root, &["for-each-ref", "refs/heads/topic"])?
                    .stdout
                    .is_empty()
            );
            ok(native(root).args(edit).output()?)?;
            assert_eq!(git(root, &["rev-parse", "topic"])?.stdout, head.as_bytes());
            let stale = [
                "refs",
                "update",
                "refs/heads/topic",
                head.trim(),
                &"0".repeat(head.trim().len()),
            ];
            assert!(!native(root).args(stale).output()?.status.success());
            ok(rgit(root, &["refs", "verify", "--strict"])?)?;
            let path = if backend == "files" {
                root.join(".git/refs/heads/topic")
            } else {
                crate::checkout_index_refs_geometric::listed_table(root)?
            };
            let saved = fs::read(&path)?;
            crate::checkout_index_refs_geometric::remove_fixture_file(&path)?;
            fs::write(&path, &saved[..4])?;
            assert_eq!(rgit(root, &["refs", "verify"])?.status.code(), Some(255));
            fs::write(&path, saved)?;

            let mut ids = make_pack(root, "first", 2)?.1;
            ids.extend(make_pack(root, "second", 2)?.1);
            let args = ["repack", "--geometric=2", "-d", "--write-midx"];
            assert!(
                !rgit(root, &["repack", "--geometric=1", "-d"])?
                    .status
                    .success()
            );
            crash(root, &args, "maintenance.pack-before-index")?;
            for id in ids {
                assert_eq!(git(root, &["cat-file", "-t", &id])?.stdout, b"blob\n");
            }
            ok(rgit(root, &args)?)?;
            git(root, &["multi-pack-index", "verify"])?;
            git(root, &["fsck", "--strict"])?;
        }
        Ok(())
    }

    #[test]
    fn journal_replay_never_overwrites_a_post_crash_edit() -> Result {
        for (hash, backend) in MATRIX {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            init(root, hash, backend)?;
            let path = root.join("tracked");
            fs::write(&path, b"next\n")?;
            fs::write(
                root.join(".git/next.patch"),
                git(root, &["diff", "--full-index"])?.stdout,
            )?;
            git(root, &["restore", "tracked"])?;
            let args = ["apply", "--3way", ".git/next.patch"];
            let index = fs::read(root.join(".git/index"))?;
            crash(root, &args, "apply.worktree-published")?;
            assert_eq!(fs::read(&path)?, b"next\n");
            fs::write(&path, b"user\n")?;
            assert!(!rgit(root, &args)?.status.success());
            assert_eq!(fs::read(&path)?, b"user\n");
            assert_eq!(fs::read(root.join(".git/index"))?, index);
            fs::write(&path, b"next\n")?;
            ok(rgit(root, &args)?)?;
            assert_eq!(git(root, &["show", ":tracked"])?.stdout, b"next\n");
            assert!(!root.join(".git/rgit-apply").exists());
        }
        Ok(())
    }

    #[test]
    fn orphan_crash_preserves_untracked_and_refuses_dirty_removal() -> Result {
        for (hash, backend) in MATRIX {
            for switch in [false, true] {
                let tmp = tempfile::tempdir()?;
                let root = tmp.path();
                init(root, hash, backend)?;
                fs::write(root.join("tracked"), b"second\n")?;
                commit(root, "second")?;
                fs::write(root.join("personal"), b"keep me")?;
                let args = if switch {
                    &["switch", "--orphan", "fresh"][..]
                } else {
                    &["checkout", "--orphan", "fresh", "HEAD~1"]
                };
                fs::write(root.join("tracked"), b"dirty\n")?;
                assert!(!native(root).args(args).output()?.status.success());
                assert_eq!(fs::read(root.join("tracked"))?, b"dirty\n");
                git(root, &["restore", "tracked"])?;
                crash(root, args, "switch.after-worktree")?;
                ok(native(root).args(args).output()?)?;
                assert_eq!(
                    git(root, &["symbolic-ref", "HEAD"])?.stdout,
                    b"refs/heads/fresh\n"
                );
                assert_eq!(fs::read(root.join("personal"))?, b"keep me");
                if switch {
                    assert!(git(root, &["ls-files"])?.stdout.is_empty());
                    assert!(!root.join("tracked").exists());
                } else {
                    assert_eq!(git(root, &["show", ":tracked"])?.stdout, b"old\n");
                    assert_eq!(fs::read(root.join("tracked"))?, b"old\n");
                }
                assert!(!root.join(".git/checkout-projection.rgit").exists());
            }
        }
        Ok(())
    }

    #[test]
    fn empty_stop_after_abort_signal_still_allows_skip_or_abort() -> Result {
        for (hash, backend) in MATRIX {
            for name in ["cherry-pick", "rebase"] {
                let tmp = tempfile::tempdir()?;
                let root = tmp.path();
                init(root, hash, backend)?;
                git(root, &["checkout", "-qb", "side"])?;
                fs::write(root.join("tracked"), b"edit\n")?;
                commit(root, "side")?;
                git(root, &["checkout", "-q", "main"])?;
                fs::write(root.join("tracked"), b"edit\n")?;
                fs::write(root.join("extra"), b"upstream\n")?;
                commit(root, "upstream")?;
                let rebase = name == "rebase";
                if rebase {
                    git(root, &["checkout", "-q", "side"])?;
                }
                let before = git(root, &["rev-parse", "HEAD"])?.stdout;
                let target = if rebase { "main" } else { "side" };
                assert!(
                    !native(root)
                        .args([name, "--empty=invalid", target])
                        .output()?
                        .status
                        .success()
                );
                crash(root, &[name, "--empty=stop", target], "integration.stopped")?;
                assert!(root.join(".git/rgit-integration").exists());
                ok(native(root)
                    .args([name, if rebase { "--abort" } else { "--skip" }])
                    .output()?)?;
                assert!(!root.join(".git/rgit-integration").exists());
                assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, before);
                assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
            }
        }
        Ok(())
    }
}

// upstream=t2005
#[cfg(all(debug_assertions, any(unix, windows)))]
#[test]
fn swapped_parent_cannot_redirect_checkout_or_apply() -> Result {
    use crate::lifecycle_support::crash::Paused;
    for apply in [true, false] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root, "sha256", "files")?;
        fs::create_dir(root.join("dir"))?;
        fs::write(root.join("dir/file"), b"base\n")?;
        commit(root, "nested")?;
        fs::write(root.join("dir/file"), b"next\n")?;
        fs::write(
            root.join(".git/change.patch"),
            git(root, &["diff", "--full-index"])?.stdout,
        )?;
        let (args, point) = if apply {
            git(root, &["restore", "dir/file"])?;
            (
                &["apply", "--3way", ".git/change.patch"][..],
                "apply.three-way-planned",
            )
        } else {
            (
                &["checkout-index", "-fu", "--", "dir/file"][..],
                "checkout-index.prepared",
            )
        };
        let index = fs::read(root.join(".git/index"))?;
        let outside = tempfile::tempdir()?;
        fs::write(outside.path().join("file"), b"outside user data")?;
        let paused = Paused::spawn(native(root).args(args), point)?;
        let mut swap =
            crate::fs_hardening_support::swap_for_link(&root.join("dir"), outside.path())?;
        let out = paused.release()?;
        assert!(!out.status.success(), "{point}: {out:?}");
        assert_eq!(fs::read(outside.path().join("file"))?, b"outside user data");
        assert_eq!(fs::read_dir(outside.path())?.count(), 1);
        swap.restore()?;
        assert_eq!(fs::read(root.join(".git/index"))?, index);
    }
    Ok(())
}

#[cfg(all(debug_assertions, target_os = "macos"))]
#[test]
fn foreign_and_damaged_sidecars_force_a_leaf_read_before_reuse() -> Result {
    use crate::lifecycle_support::crash::{Paused, expect_injected};
    use std::{
        fs::{File, FileTimes},
        os::fd::AsFd,
        time::{Duration, UNIX_EPOCH},
    };
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("main");
    fs::create_dir(&root)?;
    if !rgit_fs_macos::is_apfs(File::open(&root)?.as_fd())? {
        eprintln!("SKIP sidecar read tripwire requires APFS");
        return Ok(());
    }
    init(&root, "sha256", "files")?;
    let linked = tmp.path().join("linked");
    git(&root, &["worktree", "add", "--detach", "../linked", "HEAD"])?;
    let status = ["status", "--porcelain", "-uno"];
    for path in [&root, &linked] {
        File::options()
            .write(true)
            .open(path.join("tracked"))?
            .set_times(
                FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1500000000)),
            )?;
        git(path, &["update-index", "--refresh"])?;
        assert!(ok(rgit(path, &status)?)?.is_empty());
    }
    let sidecar = root.join(".git/rgit-apfs-gen");
    let foreign = fs::read(root.join(".git/worktrees/linked/rgit-apfs-gen"))?;
    let good = fs::read(&sidecar)?;
    assert_ne!(foreign, good);
    let tripwire = || {
        native(&root)
            .args(status)
            .env("RGIT_FAILPOINT", "inspect.before-leaf-open:error")
            .output()
    };
    assert!(ok(tripwire()?)?.is_empty());
    let mut trailing = good.clone();
    trailing.push(1);
    for bytes in [foreign, good[..good.len() / 2].to_vec(), trailing] {
        fs::write(&sidecar, &bytes)?;
        expect_injected(&tripwire()?, "inspect.before-leaf-open")?;
        assert_eq!(fs::read(&sidecar)?, bytes);
        assert!(ok(rgit(&root, &status)?)?.is_empty());
        assert_eq!(fs::read(&sidecar)?, good);
    }
    fs::remove_file(&sidecar)?;
    let paused = Paused::spawn(native(&root).args(status), "apfs-gen-cache.before-lock")?;
    fs::write(root.join("tracked"), b"new\n")?;
    // Use a distinct old second so Git cannot stat-match the previous
    // same-size index entry on filesystems with coarse timestamps.
    File::options()
        .write(true)
        .open(root.join("tracked"))?
        .set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1500000001)))?;
    git(&root, &["add", "tracked"])?;
    assert_eq!(git(&root, &["show", ":tracked"])?.stdout, b"new\n");
    let winner = ok(rgit(&root, &status)?)?;
    assert_eq!(winner, b"M  tracked\n");
    let image = fs::read(&sidecar)?;
    ok(paused.release()?)?;
    assert_eq!(fs::read(&sidecar)?, image);
    fs::write(root.join("tracked"), b"old\n")?;
    assert_eq!(ok(rgit(&root, &status)?)?, b"MM tracked\n");
    Ok(())
}
