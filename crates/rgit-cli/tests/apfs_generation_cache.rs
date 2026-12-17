//! Native observations of the cache, independent of its on-disk codec.
#![cfg(target_os = "macos")]

use std::fs::{self, File, FileTimes};
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use crate::lifecycle_support::proc::run_within;
use crate::support::{Result, git};

const STATUS: &[&str] = &["status", "--porcelain=v1", "-uno", "-z"];
const DIFF: &[&str] = &["diff", "--name-only", "-z"];
const HEAD: &[&str] = &["diff", "HEAD", "--name-only", "-z"];
const CACHE: &str = ".git/rgit-apfs-gen";
const LOCK: &str = ".git/rgit-apfs-gen.lock";
const TRIPWIRE: &str = "inspect.before-leaf-open";
const FAILPOINTS: bool = cfg!(debug_assertions);

fn fixture(hash: &str) -> Result<Option<tempfile::TempDir>> {
    let root = tempfile::tempdir()?;
    let directory = File::open(root.path())?;
    if !rgit_fs_macos::is_apfs(directory.as_fd())? {
        eprintln!("SKIP: generation-cache fixture requires native APFS");
        return Ok(None);
    }
    seed(&root.path().join("tracked"), b"old line\n")?;
    git(
        root.path(),
        &["init", "-b", "main", "--object-format", hash],
    )?;
    git(root.path(), &["add", "tracked"])?;
    git(root.path(), &["commit", "-qm", "baseline"])?;
    Ok(Some(root))
}

fn seed(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = File::create(path)?;
    file.write_all(bytes)?;
    file.set_times(
        FileTimes::new().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000)),
    )
}

// Change ctime without changing Git mode, contents or the old mtime.
// A subsequent clean content read can now seed a generation baseline.
pub(super) fn change_ctime(path: &Path) -> Result {
    use std::os::unix::fs::MetadataExt;
    let stamp = || -> std::io::Result<_> {
        let meta = fs::metadata(path)?;
        Ok((meta.ctime(), meta.ctime_nsec()))
    };
    let before = stamp()?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o644))?;
    assert_ne!(stamp()?, before);
    Ok(())
}

fn command(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command
        .current_dir(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_OPTIONAL_LOCKS")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("RGIT_FAILPOINT");
    command
}

fn output(output: Output, expected: &[u8]) {
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "{output:?}"
    );
    assert_eq!(output.stdout, expected);
}

fn clean(root: &Path, args: &[&str]) -> Result {
    output(command(root, args).output()?, b"");
    Ok(())
}

fn no_leaf_open(root: &Path, args: &[&str], expected: &[u8]) -> Result {
    output(
        command(root, args)
            .env("RGIT_FAILPOINT", format!("{TRIPWIRE}:error"))
            .output()?,
        expected,
    );
    Ok(())
}

#[test]
fn bulk_observations_match_held_file_metadata() -> Result {
    use std::os::unix::fs::{MetadataExt, symlink};

    let Some(root) = fixture("sha1")? else {
        return Ok(());
    };
    let root = root.path();
    symlink("tracked", root.join("link"))?;
    let directory = File::open(root)?;
    let entries =
        rgit_fs_macos::read_directory(directory.as_fd(), 32)?.ok_or("bulk metadata unavailable")?;
    let entry = entries
        .iter()
        .find(|entry| entry.name == b"tracked")
        .ok_or("tracked missing")?;
    let link = entries
        .iter()
        .find(|entry| entry.name == b"link")
        .ok_or("symlink missing")?;
    let file = File::open(root.join("tracked"))?;
    let stat = file.metadata()?;
    assert!(entry.is_regular());
    assert!(!link.is_regular());
    assert_eq!(entry.device, stat.dev() as i32);
    assert_eq!(entry.file_id, stat.ino());
    assert_eq!(entry.size, Some(stat.size()));
    assert_eq!(entry.mode & 0o7777, stat.mode() & 0o7777);
    assert_eq!(entry.mtime, (stat.mtime(), stat.mtime_nsec() as u32));
    assert_eq!(entry.ctime, (stat.ctime(), stat.ctime_nsec() as u32));
    assert_eq!(
        entry.generation,
        rgit_fs_macos::write_generation(file.as_fd())?
    );
    assert!(entry.generation.is_some());
    Ok(())
}

#[test]
fn both_hash_formats_reuse_per_worktree_baselines_without_leaf_opens() -> Result {
    for hash in ["sha1", "sha256"] {
        let Some(root) = fixture(hash)? else {
            return Ok(());
        };
        let path = root.path();
        fs::create_dir(path.join("sub"))?;
        for n in 0..512 {
            seed(&path.join(format!("sub/file-{n:04}")), b"payload\n")?;
        }
        git(path, &["add", "sub"])?;
        git(path, &["commit", "-qm", "add directory"])?;
        let index = fs::read(path.join(".git/index"))?;
        for args in [STATUS, DIFF, HEAD] {
            no_leaf_open(path, args, b"")?;
        }
        assert!(!path.join(CACHE).exists());
        change_ctime(&path.join("tracked"))?;
        change_ctime(&path.join("sub/file-0000"))?;
        if FAILPOINTS {
            use crate::lifecycle_support::crash::expect_injected;
            expect_injected(
                &command(path, DIFF)
                    .env("RGIT_FAILPOINT", format!("{TRIPWIRE}:error"))
                    .output()?,
                TRIPWIRE,
            )?;
        }
        clean(path, DIFF)?;
        let initial_cache = fs::read(path.join(CACHE))?;
        for args in [STATUS, DIFF, HEAD] {
            no_leaf_open(path, args, b"")?;
        }
        assert_eq!(fs::read(path.join(CACHE))?, initial_cache);
        assert_eq!(fs::read(path.join(".git/index"))?, index);

        let linked = tempfile::tempdir()?;
        let linked = linked.path().join("linked");
        git(
            path,
            &[
                "worktree",
                "add",
                "--detach",
                linked.to_str().ok_or("path")?,
            ],
        )?;
        // Populate a non-racy, independent C Git index for the linked worktree.
        seed(&linked.join("tracked"), b"old line\n")?;
        git(&linked, &["add", "tracked"])?;
        change_ctime(&linked.join("tracked"))?;
        clean(&linked, STATUS)?;
        assert!(path.join(".git/worktrees/linked/rgit-apfs-gen").is_file());
        assert_eq!(fs::read(path.join(CACHE))?, initial_cache);
        assert_eq!(fs::read(path.join(".git/index"))?, index);

        // The cached endpoint carries the stage-zero blob even when HEAD
        // differs. The patch must come from that blob without a leaf open.
        seed(&path.join("tracked"), b"new staged line\n")?;
        git(path, &["add", "tracked"])?;
        clean(path, DIFF)?;
        no_leaf_open(path, HEAD, b"tracked\0")?;
        let patch = command(path, &["diff", "HEAD", "--", "tracked"])
            .env("RGIT_FAILPOINT", format!("{TRIPWIRE}:error"))
            .output()?;
        assert!(
            patch.status.success() && patch.stderr.is_empty(),
            "{patch:?}"
        );
        assert!(
            patch.stdout.ends_with(b"-old line\n+new staged line\n"),
            "{patch:?}"
        );
    }
    Ok(())
}

#[test]
fn native_readonly_and_writable_maps_use_the_correct_paths() -> Result {
    let Some(root) = fixture("sha1")? else {
        return Ok(());
    };
    let root = root.path();
    let index = fs::read(root.join(".git/index"))?;
    change_ctime(&root.join("tracked"))?;
    clean(root, STATUS)?;
    let baseline = fs::read(root.join(CACHE))?;
    let tracked = root.join("tracked");
    let initial = rgit_fs_macos::write_generation(File::open(&tracked)?.as_fd())?
        .ok_or("unmapped APFS file has no write generation")?;
    let result = run_within(
        Command::new("python3")
            .args(["-c", MAPPINGS, env!("CARGO_BIN_EXE_rgit")])
            .arg(root)
            .arg(if FAILPOINTS { "1" } else { "0" }),
        Duration::from_secs(40),
    )?;
    output(result, b"");
    assert_eq!(fs::read(root.join(".git/index"))?, index);
    assert_eq!(fs::read(root.join(CACHE))?, baseline);
    let final_generation = rgit_fs_macos::write_generation(File::open(&tracked)?.as_fd())?
        .ok_or("final-unmapped APFS file has no write generation")?;
    assert_ne!(initial, final_generation);
    Ok(())
}

const MAPPINGS: &str = r#"
import ctypes as C
import os
from pathlib import Path
import subprocess as S
import sys
from contextlib import contextmanager

binary, root, failpoints = sys.argv[1:]
os.chdir(root)
file = Path("tracked")
libc = C.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
libc.mmap.argtypes = [C.c_void_p, C.c_size_t, C.c_int, C.c_int, C.c_int, C.c_int64]
libc.mmap.restype = C.c_void_p
libc.munmap.argtypes = [C.c_void_p, C.c_size_t]
length = file.stat().st_size
env = dict(os.environ, GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull,
           GIT_CONFIG_COUNT="0")
env.pop("GIT_CONFIG_PARAMETERS", None)
env.pop("GIT_OPTIONAL_LOCKS", None)
env.pop("RGIT_FAILPOINT", None)

@contextmanager
def mapped(access, prot):
    fd = os.open(file, access)
    try:
        address = libc.mmap(None, length, prot, 1, fd, 0)
        assert address != C.c_void_p(-1).value, C.get_errno()
    finally:
        os.close(fd)
    try:
        yield address
    finally:
        assert libc.munmap(address, length) == 0

def stamp():
    st = file.lstat()
    return st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns

def run(args, expected=b"", must_open=False, must_skip=False):
    e = env.copy()
    if failpoints == "1" and (must_open or must_skip):
        e["RGIT_FAILPOINT"] = "inspect.before-leaf-open:error"
    p = S.run([binary, *args], capture_output=True, env=e, timeout=8)
    if failpoints == "1" and must_open:
        assert p.returncode == 128 and b"inspect.before-leaf-open" in p.stderr, p
    else:
        assert p.returncode == 0 and p.stdout == expected and not p.stderr, p

status = ["status", "--porcelain=v1", "-uno", "-z"]
diff = ["diff", "--name-only", "-z"]
head = [*diff, "HEAD"]
cache = Path(".git/rgit-apfs-gen")
if failpoints == "sandwich":
    import time

    # Finish one writable mapping before sampling g1. The first writable
    # open after rewriting the fixture can itself change ctime. Only the
    # subsequent live mapping should occur between the two observations.
    with mapped(os.O_RDWR, 3):
        pass
    ready = Path(".git/ready")
    release = Path(".git/release")
    e = dict(env, RGIT_FAILPOINT="apfs-gen-cache.after-pre-generation:pause",
             RGIT_FAILPOINT_READY=os.fspath(ready), RGIT_FAILPOINT_RELEASE=os.fspath(release))
    with S.Popen([binary, *status], stdout=S.PIPE, stderr=S.PIPE, env=e) as child:
        try:
            deadline = time.monotonic() + 8
            while not ready.exists():
                assert child.poll() is None and time.monotonic() < deadline
                time.sleep(0.01)
            before = stamp()
            with mapped(os.O_RDWR, 3):
                assert stamp() == before, (before, stamp())
                release.touch()
                stdout, stderr = child.communicate(timeout=8)
                assert child.returncode == 0 and not stdout and not stderr, (stdout, stderr)
                assert stamp() == before
                assert not cache.exists(), "live mapping invalidated the post-read generation"
        finally:
            if child.poll() is None:
                child.kill()
    sys.exit(0)

saved = cache.read_bytes()
def config(*args):
    S.run(["git", "config", *args], capture_output=True, env=env, timeout=8, check=True)

# Ignore the fixture's ctime change. Without a baseline, a positive live
# generation now suffices. With a baseline, a generation change must win.
config("core.trustctime", "false")
cache.unlink()
for args in [status, diff, head]:
    run(args, must_skip=True)
assert not cache.exists()
cache.write_bytes(saved)
with mapped(os.O_RDONLY, 1):
    for args in [status, diff, head]:
        run(args, must_skip=True)
    # An O_RDWR / PROT_READ mapping may upgrade its protections later.
    with mapped(os.O_RDWR, 1):
        run(status, must_open=True)
        cache.unlink()
        for args in [status, diff, head]:
            run(args, must_open=True)
        assert not cache.exists()
        cache.write_bytes(saved)
    before = stamp()
    with mapped(os.O_RDWR, 3) as address:
        C.memmove(address, b"new line\n", length)
        assert stamp() == before
        for args, expected in [(status, b" M tracked\0"), (diff, b"tracked\0"),
                               (head, b"tracked\0")]:
            run(args, expected)
        # Disabling the baseline must not disable the live guard.
        config("rgit.apfsGenCache", "off")
        run(status, b" M tracked\0")
        run(diff, b"tracked\0")
        config("--unset", "rgit.apfsGenCache")
        # A plain Git index also detects the live edit.
        cache.unlink()
        run(status, b" M tracked\0")
        run(diff, b"tracked\0")
        run(head, b"tracked\0")
        assert not cache.exists()
        cache.write_bytes(saved)
    assert stamp() == before
    run(status, b" M tracked\0")
    run(diff, b"tracked\0")
run(status, b" M tracked\0")
run(diff, b"tracked\0")
run(head, b"tracked\0")
"#;

#[test]
fn corrupt_stale_locked_and_readonly_cache_fall_back() -> Result {
    let Some(root) = fixture("sha1")? else {
        return Ok(());
    };
    let root = root.path();
    let cache = root.join(CACHE);
    let lock = root.join(LOCK);
    change_ctime(&root.join("tracked"))?;
    clean(root, STATUS)?;
    let baseline = fs::read(&cache)?;
    for bad in [
        vec![0; baseline.len()],
        baseline[..baseline.len() - 1].to_vec(),
    ] {
        fs::write(&cache, &bad)?;
        if FAILPOINTS {
            use crate::lifecycle_support::crash::expect_injected;
            expect_injected(
                &command(root, DIFF)
                    .env("RGIT_FAILPOINT", format!("{TRIPWIRE}:error"))
                    .output()?,
                TRIPWIRE,
            )?;
            assert_eq!(fs::read(&cache)?, bad);
        }
        clean(root, DIFF)?;
        assert_eq!(fs::read(&cache)?, baseline);
    }
    fs::write(&lock, b"other writer")?;
    if FAILPOINTS {
        use crate::lifecycle_support::crash::expect_injected;
        expect_injected(
            &command(root, STATUS)
                .env("RGIT_FAILPOINT", format!("{TRIPWIRE}:error"))
                .output()?,
            TRIPWIRE,
        )?;
    }
    clean(root, STATUS)?;
    clean(root, DIFF)?;
    assert_eq!(fs::read(&lock)?, b"other writer");
    fs::remove_file(lock)?;

    // A live advisory writer disables reuse too. An abandoned inode
    // must permit reuse without any manual deletion.
    let guard = root.join(".git/.guard-rgit-apfs-gen");
    let writer = fs::File::create(&guard)?;
    writer.try_lock()?;
    if FAILPOINTS {
        crate::lifecycle_support::crash::expect_injected(
            &command(root, STATUS)
                .env("RGIT_FAILPOINT", format!("{TRIPWIRE}:error"))
                .output()?,
            TRIPWIRE,
        )?;
    }
    writer.unlock()?;
    drop(writer);
    no_leaf_open(root, DIFF, b"")?;

    let tracked = root.join("tracked");
    seed(&tracked, b"new line\n")?;
    let index = fs::read(root.join(".git/index"))?;
    output(command(root, DIFF).output()?, b"tracked\0");
    output(command(root, STATUS).output()?, b" M tracked\0");
    assert_eq!(fs::read(&cache)?, baseline);
    assert_eq!(fs::read(root.join(".git/index"))?, index);

    // No cache can be seeded in an unwritable Git directory.
    fs::remove_file(&cache)?;
    seed(&tracked, b"old line\n")?;
    let dir = root.join(".git");
    let perms = fs::metadata(&dir)?.permissions();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o555))?;
    let write_probe = File::create(dir.join("write-probe"));
    let status = command(root, STATUS).output();
    let diff = command(root, DIFF).output();
    fs::set_permissions(dir, perms)?;
    output(status?, b"");
    output(diff?, b"");
    if write_probe.is_err() {
        assert!(!cache.exists());
    } else {
        eprintln!("SKIP: current user can write the read-only Git directory");
    }
    Ok(())
}

#[test]
fn add_checks_existing_generation_even_when_ctime_is_ignored() -> Result {
    let Some(root) = fixture("sha1")? else {
        return Ok(());
    };
    let root = root.path();
    let tracked = root.join("tracked");
    change_ctime(&tracked)?;
    clean(root, STATUS)?;
    assert!(root.join(CACHE).is_file());
    git(root, &["config", "core.trustctime", "false"])?;
    // Restore the exact indexed size and mtime. Only the baseline
    // distinguishes this write from an ordinary stat match.
    seed(&tracked, b"new line\n")?;
    clean(root, &["add", "-u"])?;
    assert_eq!(git(root, &["show", ":tracked"])?.stdout, b"new line\n");
    Ok(())
}

#[test]
fn current_filemode_policy_applies_to_a_cached_file() -> Result {
    let Some(root) = fixture("sha1")? else {
        return Ok(());
    };
    let root = root.path();
    fs::set_permissions(root.join("tracked"), fs::Permissions::from_mode(0o755))?;
    git(root, &["config", "core.filemode", "false"])?;
    clean(root, STATUS)?;
    assert!(root.join(CACHE).is_file());
    no_leaf_open(root, DIFF, b"")?;

    git(root, &["config", "core.filemode", "true"])?;
    output(command(root, STATUS).output()?, b" M tracked\0");
    output(command(root, DIFF).output()?, b"tracked\0");
    Ok(())
}

#[test]
fn racy_and_converted_entries_do_not_reuse_a_baseline() -> Result {
    let Some(root) = fixture("sha1")? else {
        return Ok(());
    };
    let root = root.path();
    change_ctime(&root.join("tracked"))?;
    clean(root, STATUS)?;
    if FAILPOINTS {
        use crate::lifecycle_support::crash::expect_injected;
        let verify = || -> Result {
            expect_injected(
                &command(root, DIFF)
                    .env("RGIT_FAILPOINT", format!("{TRIPWIRE}:error"))
                    .output()?,
                TRIPWIRE,
            )
        };
        verify_opt_out(root)?;
        fs::write(root.join(".gitattributes"), b"tracked text\n")?;
        verify()?;
        fs::remove_file(root.join(".gitattributes"))?;
        File::open(root.join(".git/index"))?.set_times(
            FileTimes::new()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000)),
        )?;
        verify()?;
        clean(root, DIFF)?;
    }
    Ok(())
}

fn verify_opt_out(root: &Path) -> Result {
    use crate::lifecycle_support::crash::expect_injected;
    for value in ["false", "never"] {
        git(root, &["config", "rgit.apfsGenCache", value])?;
        expect_injected(
            &command(root, DIFF)
                .env("RGIT_FAILPOINT", format!("{TRIPWIRE}:error"))
                .output()?,
            TRIPWIRE,
        )?;
    }
    git(root, &["config", "--unset", "rgit.apfsGenCache"])?;
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn publication_crashes_leave_old_or_complete_images_and_preserve_index() -> Result {
    use crate::lifecycle_support::crash::expect_abort;
    for (point, holds_lock, published) in [
        ("apfs-gen-cache.before-lock", false, false),
        ("apfs-gen-cache.locked", true, false),
        ("apfs-gen-cache.written", true, false),
        ("apfs-gen-cache.before-rename", true, false),
        ("apfs-gen-cache.after-rename", false, true),
    ] {
        let Some(root) = fixture("sha1")? else {
            return Ok(());
        };
        let root = root.path();
        let lock = root.join(LOCK);
        let cache = root.join(CACHE);
        change_ctime(&root.join("tracked"))?;
        clean(root, STATUS)?;
        let old = fs::read(&cache)?;
        seed(&root.join("tracked"), b"new baseline content\n")?;
        git(root, &["add", "tracked"])?;
        git(root, &["commit", "-qm", "new baseline"])?;
        let index = fs::read(root.join(".git/index"))?;
        let git_head = fs::read(root.join(".git/HEAD"))?;
        expect_abort(
            &command(root, STATUS)
                .env("RGIT_FAILPOINT", point)
                .output()?,
            point,
        )?;
        assert!(!lock.exists(), "{point}");
        let guard = root.join(".git/.guard-rgit-apfs-gen");
        assert_eq!(guard.exists(), holds_lock, "{point}");
        assert_eq!(fs::read(&cache)? != old, published, "{point}");
        if holds_lock {
            let writer = fs::File::open(&guard)?;
            writer.try_lock()?;
            clean(root, STATUS)?;
            clean(root, DIFF)?;
            assert!(guard.exists());
            assert_eq!(fs::read(&cache)?, old, "{point}");
            writer.unlock()?;
            drop(writer);
        }
        if !published {
            clean(root, STATUS)?;
        }
        no_leaf_open(root, DIFF, b"")?;
        assert_eq!(fs::read(root.join(".git/index"))?, index);
        assert_eq!(fs::read(root.join(".git/HEAD"))?, git_head);
        assert!(!lock.exists(), "{point}");
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn concurrent_publication_cannot_overwrite_the_winner() -> Result {
    use crate::lifecycle_support::crash::Paused;
    let Some(root) = fixture("sha1")? else {
        return Ok(());
    };
    let root = root.path();
    change_ctime(&root.join("tracked"))?;
    let stalled = Paused::spawn(&mut command(root, STATUS), "apfs-gen-cache.before-lock")?;
    seed(&root.join("second"), b"another file\n")?;
    git(root, &["add", "second"])?;
    change_ctime(&root.join("second"))?;
    clean(root, DIFF)?;
    let winner = fs::read(root.join(CACHE))?;
    output(stalled.release()?, b"");
    assert_eq!(fs::read(root.join(CACHE))?, winner);
    no_leaf_open(root, DIFF, b"")?;
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn generation_sandwich_rejects_a_file_changed_during_the_read() -> Result {
    use crate::lifecycle_support::crash::Paused;
    let Some(root) = fixture("sha1")? else {
        return Ok(());
    };
    let root = root.path();
    change_ctime(&root.join("tracked"))?;
    let stalled = Paused::spawn(
        &mut command(root, STATUS),
        "apfs-gen-cache.after-pre-generation",
    )?;
    // Change the generation, then restore the expected bytes and old mtime
    // before the child hashes them on its existing descriptor.
    seed(&root.join("tracked"), b"new line\n")?;
    seed(&root.join("tracked"), b"old line\n")?;
    output(stalled.release()?, b"");
    assert!(!root.join(CACHE).exists());

    // A live writable mapping invalidates g2 even with the expected bytes
    // and every tracked stat field intact. This isolates the generation
    // check from the independent fstat comparison.
    output(
        run_within(
            Command::new("python3")
                .args(["-c", MAPPINGS, env!("CARGO_BIN_EXE_rgit")])
                .arg(root)
                .arg("sandwich"),
            Duration::from_secs(25),
        )?,
        b"",
    );
    clean(root, STATUS)?;
    no_leaf_open(root, DIFF, b"")?;
    Ok(())
}

#[test]
fn optional_locks_disabled_preserves_empty_cache() -> Result {
    let Some(root) = fixture("sha1")? else {
        return Ok(());
    };
    let path = root.path();
    change_ctime(&path.join("tracked"))?;
    for args in [STATUS, DIFF] {
        output(
            command(path, args)
                .env("GIT_OPTIONAL_LOCKS", "0")
                .output()?,
            b"",
        );
        assert!(!path.join(CACHE).exists());
        assert!(!path.join(LOCK).exists());
    }
    clean(path, STATUS)?;
    assert!(path.join(CACHE).exists());
    Ok(())
}
