//! C Git owns fixture generation and the post-crash object/reachability oracle.
use std::{
    io::Write,
    process::{Command, Stdio},
};

use super::*;

fn local_note(verb: &str, pid: u32) -> Result<String> {
    let out = Command::new("hostname").output()?;
    assert!(out.status.success());
    let host = text(out)?;
    assert!(!host.is_empty());
    Ok(format!("{verb} {pid} on {host}\n"))
}

fn dead_note(verb: &str) -> Result<String> {
    // Above the OS PID range and still a valid positive pid_t.
    local_note(verb, i32::MAX as u32)
}

pub(super) fn old(path: &Path, bytes: &[u8]) -> Result {
    fs::write(path, bytes)?;
    fs::File::options()
        .write(true)
        .open(path)?
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_600_000_000))?;
    Ok(())
}

pub(super) fn pin(index: &Path, verb: &str) -> Result {
    old(&index.with_extension("keep"), dead_note(verb)?.as_bytes())
}

fn packed(hash: &str) -> Result<(tempfile::TempDir, PathBuf)> {
    let tmp = fixture(hash, "files")?.ok_or("files")?;
    git(tmp.path(), &["repack", "-ad"])?;
    let idx = paths(tmp.path(), "idx")?.pop().ok_or("pack")?;
    Ok((tmp, idx))
}

fn commit(root: &Path, message: &str) -> Result {
    fs::write(root.join("tracked"), message)?;
    git(root, &["commit", "-qam", message])?;
    Ok(())
}

fn pack_object(root: &Path, oid: &str) -> Result<PathBuf> {
    let mut cmd = git_command(root)
        .args(["pack-objects", "-q", ".git/objects/pack/pack"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    writeln!(cmd.stdin.take().ok_or("stdin")?, "{oid}")?;
    let result = cmd.wait_with_output()?;
    assert!(result.status.success());
    Ok(root.join(format!(".git/objects/pack/pack-{}.idx", text(result)?)))
}

fn healthy(root: &Path, before: &BTreeSet<String>) -> Result {
    assert_eq!(&ids(root)?, before);
    git(root, &["fsck", "--strict", "--full"])?;
    Ok(())
}

#[test]
fn gc_recovers_duplicate_and_unique_stale_keeps_together() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let Some(tmp) = fixture(hash, backend)? else {
                continue;
            };
            let root = tmp.path();
            let orphan_id = orphan(root, "unreachable")?;
            git(root, &["repack", "-ad", "--cruft"])?;
            let cruft = paths(root, "mtimes")?.pop().ok_or("cruft pack")?;
            let unique = paths(root, "idx")?
                .into_iter()
                .find(|p| p.with_extension("mtimes") != cruft)
                .ok_or("main pack")?;
            let head = text(git(root, &["rev-parse", "HEAD"])?)?;
            assert!(!loose_path(root, &head).exists());
            let blob = text(git(root, &["rev-parse", "HEAD:tracked"])?)?;
            let duplicate = pack_object(root, &blob)?;
            assert_ne!(duplicate, unique);
            pin(&unique, "fetch-pack")?;
            pin(&duplicate, "receive-pack")?;
            commit(root, "pinned by user")?;
            git(root, &["repack", "-d"])?;
            let pinned = paths(root, "idx")?
                .into_iter()
                .find(|p| p != &duplicate && p != &unique && p.with_extension("mtimes") != cruft)
                .ok_or("user pack")?;
            old(&pinned.with_extension("keep"), b"administrative pin\n")?;
            let original = fs::read(pinned.with_extension("pack"))?;
            commit(root, "new work")?;
            let temp = root.join(".git/objects/pack/tmp_pack_p9nT1B");
            old(&temp, b"abandoned transfer")?;
            let all = ids(root)?;
            assert!(all.contains(&orphan_id));
            let refs = git(root, &["rev-list", "--objects", "--all"])?.stdout;
            ok(
                root,
                &["-c", "gc.worktreePruneExpire=never", "gc", "--no-detach"],
            )?;
            assert!(!temp.exists());
            for idx in [unique, duplicate] {
                for ext in ["keep", "idx", "pack", "rev", "bitmap"] {
                    assert!(!idx.with_extension(ext).exists(), "{hash} {idx:?}.{ext}");
                }
            }
            assert_eq!(
                fs::read(pinned.with_extension("keep"))?,
                b"administrative pin\n"
            );
            assert_eq!(fs::read(pinned.with_extension("pack"))?, original);
            assert!(pinned.exists() && cruft.exists());
            assert_eq!(git(root, &["rev-list", "--objects", "--all"])?.stdout, refs);
            healthy(root, &all)?;
            pack_oracle(root)?;
            git(root, &["rev-list", "--test-bitmap", "HEAD"])?;
        }
    }
    Ok(())
}

#[test]
fn preserve_live_foreign_fresh_malformed_and_explicit_pins() -> Result {
    let tmp = fixture("sha1", "files")?.ok_or("fixture")?;
    let root = tmp.path();
    ok(root, REPACK_MIDX)?;
    let idx = paths(root, "idx")?.pop().ok_or("pack")?;
    let keep = idx.with_extension("keep");
    let original = fs::read(idx.with_extension("pack"))?;
    let before = ids(root)?;
    let mut child = git_command(root)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .spawn()?;
    let live = local_note("fetch-pack", child.id())?;
    old(&keep, live.as_bytes())?;
    let outcome = ok(root, &["gc"]);
    assert!(child.try_wait()?.is_none());
    drop(child.stdin.take());
    assert!(child.wait()?.success());
    outcome?;
    assert_eq!(fs::read(&keep)?, live.as_bytes());
    for note in [
        b"".as_slice(),
        b"please retain",
        b"fetch-pack 123\n",
        b"fetch-pack 123 on invalid.example\n",
        b"receive-pack 4 on a\0b\n",
        b"fetch-pack 9 on \xff\n",
        &vec![b'z'; 8192],
    ] {
        old(&keep, note)?;
        ok(root, &["repack", "-ad", "--pack-kept-objects"])?;
        assert_eq!(fs::read(&keep)?, note);
        assert_eq!(fs::read(idx.with_extension("pack"))?, original);
    }
    let note = dead_note("fetch-pack")?;
    fs::write(&keep, &note)?;
    ok(root, &["repack", "-ad"])?;
    assert_eq!(fs::read(&keep)?, note.as_bytes());
    old(&keep, note.as_bytes())?;
    let flag = format!(
        "--keep-pack={}",
        idx.file_name().ok_or("index name")?.to_string_lossy()
    );
    for args in [
        &["repack", "-ad", "--no-pack-kept-objects"][..],
        &["repack", "-ad", "--pack-kept-objects", &flag],
        &["repack", "--cruft", "-d", &flag],
        &["repack", "-a"],
        &["gc", "--keep-largest-pack"],
        &["-c", "gc.staleFetchKeepExpire=never", "gc"],
        &["-c", "gc.staleFetchKeepExpire=never", "repack", "-ad"],
        &[
            "-c",
            "gc.staleFetchKeepExpire=100.years.ago",
            "repack",
            "-ad",
        ],
    ] {
        ok(root, args)?;
        assert_eq!(fs::read(&keep)?, note.as_bytes(), "{args:?}");
        assert_eq!(fs::read(idx.with_extension("pack"))?, original);
    }
    git(root, &["config", "gc.staleFetchKeepExpire", "never"])?;
    ok(root, &["gc", "--cruft"])?;
    assert!(keep.is_file());
    ok(
        root,
        &["-c", "gc.staleFetchKeepExpire=1.day.ago", "repack", "-ad"],
    )?;
    assert!(!keep.exists());
    healthy(root, &before)
}

#[test]
fn identical_output_unpins_without_unlinking_the_pack() -> Result {
    let tmp = fixture("sha256", "files")?.ok_or("fixture")?;
    let root = tmp.path();
    ok(root, REPACK_MIDX)?;
    let idx = paths(root, "idx")?.pop().ok_or("index")?;
    let before = ids(root)?;
    for args in [
        &["repack", "-ad"][..],
        &["gc"],
        &["repack", "--cruft", "-d"],
    ] {
        pin(&idx, "receive-pack")?;
        ok(root, args)?;
        assert!(!idx.with_extension("keep").exists());
        assert!(idx.exists() && idx.with_extension("pack").exists());
        healthy(root, &before)?;
    }
    Ok(())
}

#[test]
fn cruft_expiry_preserves_stale_objects_and_their_dependencies() -> Result {
    let (tmp, _) = packed("sha1")?;
    let root = tmp.path();
    commit(root, "otherwise expired")?;
    let head = text(git(root, &["rev-parse", "HEAD"])?)?;
    let idx = pack_object(root, &head)?;
    fs::remove_file(loose_path(root, &head))?;
    pin(&idx, "fetch-pack")?;
    git(root, &["reset", "--hard", "HEAD^"])?;
    git(root, &["reflog", "expire", "--expire=all", "--all"])?;
    assert!(!text(git(root, &["rev-list", "--all"])?)?.contains(&head));
    let before = ids(root)?;
    ok(root, &["gc", "--cruft", "--prune=now"])?;
    assert!(!idx.with_extension("keep").exists());
    assert!(!paths(root, "mtimes")?.is_empty());
    healthy(root, &before)
}

#[cfg(unix)]
#[test]
fn refuse_nonregular_pins_and_only_expire_standalone_temps() -> Result {
    use std::os::unix::fs::symlink;
    let (tmp, idx) = packed("sha1")?;
    let root = tmp.path();
    let dir = idx.parent().ok_or("pack dir")?;
    let foreign = root.join("foreign");
    old(&foreign, dead_note("fetch-pack")?.as_bytes())?;
    let keep = idx.with_extension("keep");
    symlink(&foreign, &keep)?;
    assert!(!rgit(root, &["gc"])?.status.success());
    assert!(keep.is_symlink() && idx.is_file() && foreign.is_file());
    fs::remove_file(&keep)?;
    fs::create_dir(&keep)?;
    assert!(!rgit(root, &["repack", "-ad"])?.status.success());
    fs::remove_dir(&keep)?;
    for name in [
        "tmp_pack_abcdef",
        "tmp_idx_A1b2c3",
        "tmp_pack_",
        "tmp_pack_abc.lock",
        "tmp_pack_other.keep",
        "other",
    ] {
        old(&dir.join(name), b"old")?;
    }
    fs::write(dir.join("tmp_pack_fresh1"), b"fresh")?;
    fs::create_dir(dir.join("tmp_idx_folder"))?;
    symlink(&foreign, dir.join("tmp_pack_linked"))?;
    for args in [
        &["gc", "--no-prune"][..],
        &["-c", "gc.pruneExpire=never", "gc"],
        &["repack", "-ad"],
    ] {
        ok(root, args)?;
        assert!(dir.join("tmp_pack_abcdef").is_file() && dir.join("tmp_idx_A1b2c3").is_file());
    }
    ok(root, &["gc"])?;
    for name in ["tmp_pack_abcdef", "tmp_idx_A1b2c3"] {
        assert!(!dir.join(name).exists());
    }
    for name in [
        "tmp_pack_",
        "tmp_pack_abc.lock",
        "tmp_pack_other.keep",
        "other",
        "tmp_pack_fresh1",
        "tmp_idx_folder",
        "tmp_pack_linked",
    ] {
        assert!(dir.join(name).exists(), "{name}");
    }
    assert_eq!(fs::read(foreign)?, dead_note("fetch-pack")?.as_bytes());
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn stale_keep_crash_cuts_preserve_all_objects() -> Result {
    use lifecycle_support::crash::{expect_abort, with_failpoint};
    for hash in ["sha1", "sha256"] {
        for args in [REPACK_MIDX, &["gc", "--cruft", "--no-detach"]] {
            for (point, marker, index) in [
                ("maintenance.before-stale-keep-unlink", true, true),
                ("maintenance.after-stale-keep-unlink", false, true),
                ("maintenance.old-index-removed", false, false),
            ] {
                let (tmp, idx) = packed(hash)?;
                let root = tmp.path();
                pin(&idx, "fetch-pack")?;
                commit(root, "unique tip")?;
                let before = ids(root)?;
                let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
                cmd.current_dir(root).args(args);
                with_failpoint(&mut cmd, &format!("{point}:abort"));
                expect_abort(&cmd.output()?, point)?;
                assert_eq!(idx.with_extension("keep").exists(), marker);
                assert_eq!(idx.exists(), index);
                assert!(idx.with_extension("pack").exists());
                assert_eq!(paths(root, "pack")?.len(), 2);
                assert!(!paths(root, "bitmap")?.is_empty());
                healthy(root, &before)?;
                pack_oracle(root)?;
                git(root, &["rev-list", "--test-bitmap", "HEAD"])?;
                // Only this crashed subprocess owned locks in the private fixture.
                for lock in paths(root, "lock")? {
                    fs::remove_file(lock)?;
                }
                ok(root, args)?;
                healthy(root, &before)?;
                assert!(!idx.with_extension("keep").exists());
            }
        }
    }
    Ok(())
}

#[cfg(all(debug_assertions, unix))]
#[test]
fn stale_keep_cas_refuses_swapped_inputs_and_replacements() -> Result {
    use lifecycle_support::crash::Paused;
    use std::os::unix::fs::symlink;
    for swap in [
        "inode",
        "mtime",
        "bytes",
        "symlink",
        "generation",
        "guard",
        "temp",
    ] {
        let (tmp, idx) = packed("sha1")?;
        let root = tmp.path();
        pin(&idx, "receive-pack")?;
        let keep = idx.with_extension("keep");
        let saved = root.join("saved");
        let temp = root.join(".git/objects/pack/tmp_idx_123456");
        old(&temp, b"temp")?;
        commit(root, "next")?;
        let before = ids(root)?;
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
        cmd.current_dir(root).arg("gc");
        let cut = if swap == "temp" {
            "maintenance.before-temp-unlink"
        } else {
            "maintenance.before-stale-keep-unlink"
        };
        let paused = Paused::spawn(&mut cmd, cut)?;
        let mut bytes = dead_note("receive-pack")?.into_bytes();
        match swap {
            "inode" => {
                fs::rename(&keep, &saved)?;
                old(&keep, &bytes)?;
            }
            "mtime" => fs::write(&keep, &bytes)?,
            "bytes" => {
                bytes[0] = b'R';
                old(&keep, &bytes)?;
            }
            "symlink" => {
                fs::rename(&keep, &saved)?;
                symlink(&saved, &keep)?;
            }
            "generation" => {
                let new = paths(root, "idx")?
                    .into_iter()
                    .find(|p| p != &idx)
                    .ok_or("replacement")?;
                fs::rename(&new, &saved)?;
                fs::copy(&saved, new)?;
            }
            "guard" => {
                let guard = root.join(".git/objects/.guard-rgit-maintenance");
                fs::rename(&guard, &saved)?;
                fs::write(&guard, b"foreign")?;
            }
            "temp" => {
                fs::rename(&temp, &saved)?;
                old(&temp, b"keep")?;
            }
            _ => unreachable!(),
        }
        let out = paused.release()?;
        if swap == "temp" {
            assert!(out.status.success(), "{out:?}");
            assert_eq!(fs::read(&temp)?, b"keep");
        } else {
            assert!(!out.status.success(), "{swap} {out:?}");
            assert_eq!(fs::read(&keep)?, bytes);
            assert!(idx.exists() && idx.with_extension("pack").exists());
        }
        healthy(root, &before)?;
    }
    Ok(())
}

#[test]
fn duplicate_can_retire_against_only_a_retained_pack() -> Result {
    for hash in ["sha1", "sha256"] {
        let (tmp, main) = packed(hash)?;
        let root = tmp.path();
        old(&main.with_extension("keep"), b"")?;
        let oid = text(git(root, &["rev-parse", "HEAD:tracked"])?)?;
        let duplicate = pack_object(root, &oid)?;
        pin(&duplicate, "receive-pack")?;
        let before = ids(root)?;
        ok(root, &["repack", "-ad", "--write-midx"])?;
        assert_eq!(paths(root, "idx")?, vec![main.clone()]);
        assert!(main.with_extension("keep").is_file());
        assert!(!duplicate.with_extension("keep").exists());
        assert!(!duplicate.with_extension("pack").exists());
        healthy(root, &before)?;
        pack_oracle(root)?;
    }
    Ok(())
}

#[test]
fn geometric_recovery_only_unpins_selected_packs() -> Result {
    let (tmp, idx) = packed("sha1")?;
    let root = tmp.path();
    pin(&idx, "fetch-pack")?;
    ok(root, &["repack", "--geometric=2", "-d"])?;
    assert!(idx.with_extension("keep").is_file());
    commit(root, "geometric")?;
    git(root, &["repack", "-d"])?;
    assert_eq!(paths(root, "idx")?.len(), 2);
    let before = ids(root)?;
    ok(root, &["repack", "--geometric=4", "-d", "--write-midx"])?;
    assert!(!idx.with_extension("keep").exists());
    assert_eq!(paths(root, "pack")?.len(), 1);
    healthy(root, &before)?;
    pack_oracle(root)
}

#[test]
fn invalid_expiry_and_foreign_locks_fail_closed() -> Result {
    let (tmp, idx) = packed("sha1")?;
    let root = tmp.path();
    pin(&idx, "fetch-pack")?;
    commit(root, "lock contention")?;
    let before = ids(root)?;
    for value in ["nonsense", "-1.day.ago"] {
        let setting = format!("gc.staleFetchKeepExpire={value}");
        assert!(!rgit(root, &["-c", &setting, "gc"])?.status.success());
        assert_eq!(paths(root, "idx")?, vec![idx.clone()]);
    }
    let lock = idx.with_extension("keep.lock");
    fs::write(&lock, b"another writer")?;
    assert!(!rgit(root, &["repack", "-ad"])?.status.success());
    assert_eq!(fs::read(&lock)?, b"another writer");
    assert!(idx.with_extension("keep").is_file() && idx.exists());
    healthy(root, &before)
}

#[test]
fn global_and_environment_opt_out_obey_config_precedence() -> Result {
    let (tmp, idx) = packed("sha256")?;
    let root = tmp.path();
    pin(&idx, "fetch-pack")?;
    let temp = idx.with_file_name("tmp_pack_000abc");
    old(&temp, b"stale")?;
    let global = root.join("global");
    fs::write(
        &global,
        b"[gc]\n staleFetchKeepExpire = never\n pruneExpire = never\n",
    )?;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", &global)
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "gc.staleFetchKeepExpire")
        .env("GIT_CONFIG_VALUE_0", "never")
        .env_remove("GIT_CONFIG_PARAMETERS");
    let out = cmd.arg("gc").output()?;
    assert!(out.status.success(), "{out:?}");
    assert!(idx.with_extension("keep").exists() && temp.exists());
    let out = Command::new(env!("CARGO_BIN_EXE_rgit"))
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", &global)
        .env("GIT_CONFIG_COUNT", "0")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .args(["-c", "gc.pruneExpire=1.day.ago", "gc"])
        .output()?;
    assert!(out.status.success(), "{out:?}");
    assert!(idx.with_extension("keep").exists() && !temp.exists());
    Ok(())
}

#[test]
fn fetch_pack_notes_round_trip_through_gc() -> Result {
    for flag in ["--keep", "--lock-pack"] {
        let src = fixture("sha1", "files")?.ok_or("source")?;
        let dst = tempfile::tempdir()?;
        let root = dst.path();
        git(root, &["init", "-q", "-b", "main", "--object-format=sha1"])?;
        let child = Command::new(env!("CARGO_BIN_EXE_rgit"))
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
            .args(["fetch-pack", flag, "--all"])
            .arg(src.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let pid = child.id();
        let out = child.wait_with_output()?;
        assert!(out.status.success(), "{out:?}");
        let keep = paths(root, "keep")?.pop().ok_or("fetch marker")?;
        let note = local_note("fetch-pack", pid)?;
        assert_eq!(fs::read(&keep)?, note.as_bytes());
        let head = text(git(src.path(), &["rev-parse", "HEAD"])?)?;
        git(root, &["update-ref", "refs/heads/main", &head])?;
        let before = ids(src.path())?;
        ok(root, &["gc"])?;
        assert!(keep.exists());
        old(&keep, note.as_bytes())?;
        ok(root, &["gc"])?;
        assert!(!keep.exists());
        healthy(root, &before)?;
    }
    Ok(())
}

#[cfg(all(debug_assertions, unix))]
#[test]
fn stale_keep_refuses_replaced_publication_before_verification() -> Result {
    use lifecycle_support::crash::Paused;
    for swap in ["manifest", "index", "ancestor"] {
        let (tmp, idx) = packed("sha1")?;
        let root = tmp.path();
        pin(&idx, "fetch-pack")?;
        git(root, &["multi-pack-index", "write"])?;
        let objects = root.join(".git/objects");
        let midx = objects.join("pack/multi-pack-index");
        let old_midx = fs::read(&midx)?;
        commit(root, "new tip")?;
        let before = ids(root)?;
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
        cmd.current_dir(root).args(REPACK_MIDX);
        let paused = Paused::spawn(&mut cmd, "maintenance.before-retire")?;
        let saved = root.join("saved");
        let output = paths(root, "idx")?
            .into_iter()
            .find(|p| p != &idx)
            .ok_or("new pack")?;
        match swap {
            "manifest" => {
                assert_ne!(fs::read(&midx)?, old_midx);
                fs::rename(&midx, &saved)?;
                fs::write(&midx, &old_midx)?;
            }
            "index" => fs::rename(&output, &saved)?,
            "ancestor" => {
                fs::rename(&objects, &saved)?;
                fs::create_dir_all(objects.join("pack"))?;
            }
            _ => unreachable!(),
        }
        let out = paused.release()?;
        match swap {
            "manifest" => fs::rename(&saved, &midx)?,
            "index" => fs::rename(&saved, &output)?,
            "ancestor" => {
                fs::remove_dir(objects.join("pack"))?;
                fs::remove_dir(&objects)?;
                fs::rename(&saved, &objects)?;
            }
            _ => unreachable!(),
        }
        assert!(
            !out.status.success(),
            "{swap} unexpectedly succeeded: {out:?}"
        );
        assert!(
            idx.exists()
                && idx.with_extension("keep").exists()
                && idx.with_extension("pack").exists(),
            "{swap}"
        );
        healthy(root, &before)?;
    }
    Ok(())
}

#[cfg(all(debug_assertions, unix))]
#[test]
fn stale_keep_refuses_new_manifest_during_retirement() -> Result {
    use lifecycle_support::crash::Paused;
    let (tmp, idx) = packed("sha256")?;
    let root = tmp.path();
    pin(&idx, "fetch-pack")?;
    git(root, &["multi-pack-index", "write"])?;
    let midx = root.join(".git/objects/pack/multi-pack-index");
    let bytes = fs::read(&midx)?;
    fs::remove_file(&midx)?;
    commit(root, "new tip")?;
    let before = ids(root)?;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.current_dir(root).args(["repack", "-ad"]);
    let paused = Paused::spawn(&mut cmd, "maintenance.before-retire")?;
    fs::write(&midx, bytes)?;
    let out = paused.release()?;
    assert!(!out.status.success(), "{out:?}");
    assert!(idx.exists() && idx.with_extension("keep").exists());
    healthy(root, &before)
}
