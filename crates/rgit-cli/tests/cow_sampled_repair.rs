//! PWR-669. Independent C Git stat caches and native extent observations.
use crate::{
    cow_reflink_worktree::{Probe, clean, init, payload, rgit_command, unshare},
    support::{Result, git},
};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Output,
};

// 99 rows sample exactly the even positions. The first five nonempty
// even rows vote. tool.sh (97) is outside the sample and z (98) is last.
const VOTERS: [&str; 5] = ["big.bin", "f02", "f04", "f06", "f08"];

fn fixture(root: &Path, last: bool) -> Result<(PathBuf, PathBuf, Probe)> {
    let probe = Probe::new(root);
    let main = root.join("main");
    let linked = root.join("linked");
    init(&main, "sha256", "reftable")?;
    for n in 1..=96 {
        fs::write(main.join(format!("f{n:02}")), [])?;
    }
    fs::write(main.join("z"), [])?;
    let paths = VOTERS
        .into_iter()
        .chain(["tool.sh"])
        .chain(last.then_some("z"));
    for (n, name) in paths.clone().enumerate() {
        fs::write(main.join(name), payload(n as u64 + 1, 16384))?;
        fs::File::open(main.join(name))?.sync_all()?;
    }
    git(&main, &["add", "."])?;
    git(&main, &["commit", "-qm", "fixture"])?;
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "twin",
            linked.to_str().ok_or("path")?,
            "HEAD",
        ],
    )?;
    for name in paths {
        unshare(&linked.join(name))?;
        fs::File::open(linked.join(name))?.sync_all()?;
    }
    clean(&linked)?;
    Ok((main, linked, probe))
}

fn success(output: Output) -> Result<String> {
    let trace = String::from_utf8(output.stderr)?;
    assert!(output.status.success(), "{trace}");
    Ok(trace)
}

fn run(linked: &Path, op: &str, samples: usize) -> Result {
    let trace = success(
        rgit_command(linked)
            .env("RGIT_TEST_COUNT_IO", "1")
            .args([op, "--detach", "HEAD"])
            .output()?,
    )?;
    if cfg!(debug_assertions) && cfg!(any(target_os = "macos", target_os = "linux")) {
        assert_eq!(
            trace.matches("rgit-test-io cow-sample ").count(),
            samples,
            "{trace}"
        );
    }
    Ok(())
}

#[test]
fn four_private_matches_wait_five_repair_unsampled_files() -> Result {
    for op in ["switch", "checkout"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let (main, linked, probe) = fixture(&root, false)?;
        let tool = linked.join("tool.sh");
        let before = fs::metadata(&tool)?.ino();
        // An edited file must not vote.
        let voter = linked.join("f08");
        let content = fs::read(&voter)?;
        fs::write(&voter, payload(99, 16384))?;
        fs::File::open(&voter)?.sync_all()?;
        run(&linked, op, 50)?;
        assert_eq!(fs::metadata(&tool)?.ino(), before);
        probe.assert_sharing(&main.join("tool.sh"), &tool, false);
        // Identical bytes, new inode. HEAD is already there, so the command
        // leaves the index alone and the stale stat row must not vote.
        fs::write(&voter, content)?;
        unshare(&voter)?;
        fs::File::open(&voter)?.sync_all()?;
        run(&linked, op, 50)?;
        assert_eq!(fs::metadata(&tool)?.ino(), before);
        probe.assert_sharing(&main.join("tool.sh"), &tool, false);
        clean(&linked)?;
        run(&linked, op, 50)?;
        assert_eq!(fs::metadata(&tool)?.ino() != before, probe.cow);
        probe.assert_sharing(&main.join("tool.sh"), &tool, true);
        probe.assert_sharing(&main.join("big.bin"), &linked.join("big.bin"), true);
        if probe.cow {
            run(&linked, op, 1)?;
        }
        clean(&linked)?;
        clean(&main)?;
    }
    Ok(())
}

#[test]
fn sharing_in_slot_fifty_vetoes_repair() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let (main, linked, probe) = fixture(&root, true)?;
    if !probe.cow {
        return Ok(());
    }
    let last = linked.join("z");
    fs::remove_file(&last)?;
    let flag = if cfg!(target_os = "macos") {
        "-c"
    } else {
        "--reflink=always"
    };
    success(
        std::process::Command::new("cp")
            .arg(flag)
            .arg(main.join("z"))
            .arg(&last)
            .output()?,
    )?;
    clean(&linked)?;
    probe.assert_sharing(&main.join("z"), &last, true);
    let first = linked.join("big.bin");
    let before = fs::metadata(&first)?.ino();
    run(&linked, "switch", 50)?;
    assert_eq!(fs::metadata(&first)?.ino(), before);
    probe.assert_sharing(&main.join("big.bin"), &first, false);
    Ok(())
}

#[test]
fn both_opt_outs_skip_the_probe() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let (main, linked, probe) = fixture(&root, false)?;
    for (key, value) in [("rgit.cowCheckout", "never"), ("checkout.reflink", "false")] {
        git(&linked, &["config", key, value])?;
        run(&linked, "checkout", 0)?;
        probe.assert_sharing(&main.join("big.bin"), &linked.join("big.bin"), false);
        git(&linked, &["config", "--unset", key])?;
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn post_checkout_lock_contention_and_concurrent_add_preserve_the_exact_index() -> Result {
    use std::time::{Duration, Instant};
    for busy in [true, false] {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let (main, linked, probe) = fixture(&root, false)?;
        if !probe.cow {
            return Ok(());
        }
        let ready = root.join("ready");
        let release = root.join("release");
        let mut child = rgit_command(&linked)
            .env("RGIT_FAILPOINT", "cow.before-repair:pause")
            .env("RGIT_FAILPOINT_READY", &ready)
            .env("RGIT_FAILPOINT_RELEASE", &release)
            .args(["checkout", "--detach", "HEAD"])
            .spawn()?;
        let start = Instant::now();
        while !ready.exists() {
            assert!(child.try_wait()?.is_none(), "repair never reached the lock");
            assert!(start.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(10));
        }
        let admin = main.join(".git/worktrees/linked");
        let lock = admin.join("index.lock");
        let path = linked.join("big.bin");
        let before = fs::metadata(&path)?.ino();
        if busy {
            fs::write(&lock, b"other writer")?;
        } else {
            // Stage a different image, then restore the sampled bytes.
            // Using the old index would replace this inode.
            let original = fs::read(&path)?;
            fs::write(&path, b"concurrent stage")?;
            git(&linked, &["add", "big.bin"])?;
            fs::write(&path, original)?;
        }
        let index = fs::read(admin.join("index"))?;
        fs::write(&release, [])?;
        assert!(child.wait()?.success());
        assert_eq!(fs::read(admin.join("index"))?, index);
        assert_eq!(fs::metadata(path)?.ino(), before);
        if busy {
            assert_eq!(fs::read(lock)?, b"other writer");
        } else {
            assert_eq!(
                git(&linked, &["show", ":big.bin"])?.stdout,
                b"concurrent stage"
            );
        }
        probe.assert_sharing(&main.join("tool.sh"), &linked.join("tool.sh"), !busy);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn apfs_live_and_final_unmap_edits_survive_automatic_repair() -> Result {
    for phase in ["live", "final-unmap"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let (main, linked, probe) = fixture(&root, true)?;
        if !probe.cow {
            return Ok(());
        }
        let output = std::process::Command::new("python3")
            .arg("-I")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/reshare_mmap.py"))
            .arg(env!("CARGO_BIN_EXE_rgit"))
            .arg(&main)
            .arg(&linked)
            .arg(phase)
            .arg("--sampled")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", main.join("no-global-config"))
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("RGIT_FAILPOINT")
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let evidence = String::from_utf8(output.stdout)?;
        eprintln!("{evidence}");
        if evidence.starts_with("SKIP:") {
            return Ok(());
        }
        assert!(evidence.starts_with("PASS: APFS reshare"));
        let mut expected = fs::read(main.join("big.bin"))?;
        expected[..4096].iter_mut().for_each(|byte| *byte ^= 0xff);
        if phase == "live" {
            expected[4096..8192]
                .iter_mut()
                .for_each(|byte| *byte ^= 0x0f);
        }
        assert_eq!(fs::read(linked.join("big.bin"))?, expected);
        probe.assert_sharing(&main.join("tool.sh"), &linked.join("tool.sh"), true);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn apfs_clone_batches_checkout_metadata_and_only_exempts_provenance() -> Result {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let probe = Probe::new(&root);
    if !probe.cow {
        return Ok(());
    }
    let main = root.join("main");
    init(&main, "sha1", "files")?;
    let source = main.join("file");
    fs::write(&source, payload(42, 16384))?;
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600))?;
    for key in ["com.apple.provenance.extra", "test.user"] {
        success(
            std::process::Command::new("xattr")
                .args(["-w", key, "value"])
                .arg(&source)
                .output()?,
        )?;
    }
    fs::File::open(&source)?
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1234567890))?;
    git(&main, &["add", "file"])?;
    git(&main, &["commit", "-qm", "metadata"])?;
    let ordinary = root.join("ordinary");
    fs::write(&ordinary, b"mode oracle")?;
    let linked = root.join("linked");
    success(
        rgit_command(&main)
            .args(["worktree", "add", "--detach"])
            .arg(&linked)
            .arg("HEAD")
            .output()?,
    )?;
    let clone = linked.join("file");
    let meta = fs::metadata(&clone)?;
    assert_eq!(
        meta.mode() & 0o7777,
        fs::metadata(ordinary)?.mode() & 0o7777
    );
    assert_ne!(meta.modified()?, fs::metadata(&source)?.modified()?);
    assert_eq!(meta.modified()?, meta.created()?);
    let attrs = std::process::Command::new("xattr").arg(&clone).output()?;
    assert!(attrs.status.success());
    assert!(
        String::from_utf8(attrs.stdout)?
            .lines()
            .all(|name| name == "com.apple.provenance")
    );
    assert_eq!(fs::read(&source)?, fs::read(&clone)?);
    probe.assert_sharing(&source, &clone, true);
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn repair_io_failure_leaves_checkout_committed_and_retryable() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let (main, linked, probe) = fixture(&root, false)?;
    if !probe.cow {
        return Ok(());
    }
    let path = linked.join("big.bin");
    let before = fs::metadata(&path)?.ino();
    success(
        rgit_command(&linked)
            .env("RGIT_FAILPOINT", "worktree.reshare.before-clone:error")
            .args(["switch", "--detach", "HEAD"])
            .output()?,
    )?;
    assert_eq!(git(&linked, &["branch", "--show-current"])?.stdout, b"");
    assert_eq!(fs::metadata(&path)?.ino(), before);
    assert!(!main.join(".git/rgit-cow-ledger.lock").exists());
    // The same detached checkout should now retry maintenance.
    run(&linked, "switch", 50)?;
    assert_ne!(fs::metadata(&path)?.ino(), before);
    probe.assert_sharing(&main.join("big.bin"), &path, true);
    clean(&linked)
}
