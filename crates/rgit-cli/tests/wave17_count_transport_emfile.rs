//! Wave 17 inventory, fetch and low-descriptor regressions.
use crate::support::{Result, fixture, git, git_command, rgit_subprocess, same};
use std::fs;

#[test]
fn count_uses_fanout_and_checks_loose_duplicates() -> Result {
    for hash in ["sha1", "sha256"] {
        for version in ["1", "2"] {
            let dir = fixture(hash)?;
            let root = dir.path();
            git(root, &["config", "pack.indexVersion", version])?;
            // Leave the original loose objects alongside their packed copies.
            git(root, &["repack", "-a"])?;
            fs::write(root.join("new"), b"loose only")?;
            git(root, &["hash-object", "-w", "new"])?;
            for flags in ["-H", "-v", "-vH"] {
                same(root, &["count-objects", flags])?;
            }
            let out = git(root, &["count-objects", "-v"])?;
            assert!(String::from_utf8(out.stdout)?.contains("prune-packable: 4\n"));
            // Cross the buffered scan threshold with packed and loose-only names.
            for i in 0..48 {
                fs::write(root.join(format!("path-{i}")), format!("content {i}"))?;
            }
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", "dense"])?;
            git(root, &["repack", "-a"])?;
            fs::write(root.join("unique"), b"loose and absent from both packs")?;
            git(root, &["hash-object", "-w", "unique"])?;
            same(root, &["count-objects", "-v"])?;
        }
    }
    Ok(())
}

#[test]
fn empty_standalone_midx_reports_no_packs() -> Result {
    let dir = fixture("sha1")?;
    let root = dir.path();
    let out = rgit_subprocess(root, &["multi-pack-index", "write"])?;
    assert_eq!(out.status.code(), Some(255));
    assert_eq!(out.stderr, b"error: no pack files to index.\n");
    assert!(!root.join(".git/objects/pack/multi-pack-index").exists());
    assert!(
        rgit_subprocess(root, &["multi-pack-index", "write", "--incremental"])?
            .status
            .success()
    );
    Ok(())
}

#[test]
fn fetch_follows_advertised_head_only_for_configured_tracking() -> Result {
    let upstream = fixture("sha1")?;
    for format in ["files", "reftable"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &["init", "-b", "main", &format!("--ref-format={format}")],
        )?;
        git(
            root,
            &[
                "remote",
                "add",
                "origin",
                upstream.path().to_str().ok_or("path")?,
            ],
        )?;
        let name = "refs/remotes/origin/HEAD";
        let target = || -> Result<Vec<u8>> {
            Ok(git_command(root)
                .args(["symbolic-ref", "-q", name])
                .output()?
                .stdout)
        };
        let fetch = |args: &[&str]| -> Result {
            let out = rgit_subprocess(root, args)?;
            assert!(out.status.success(), "{out:?}");
            Ok(())
        };
        fetch(&["fetch", "--dry-run", "origin"])?;
        assert!(target()?.is_empty());
        fetch(&["fetch", "origin", "main"])?;
        assert!(target()?.is_empty());
        git(root, &["config", "remote.origin.followRemoteHEAD", "never"])?;
        fetch(&["fetch", "origin"])?;
        assert!(target()?.is_empty());
        git(
            root,
            &["config", "--unset", "remote.origin.followRemoteHEAD"],
        )?;
        git(root, &["reset", "--hard", "origin/main"])?;
        fetch(&["pull", "--ff-only", "origin", "other"])?;
        assert!(target()?.is_empty());
        git(root, &["config", "core.logAllRefUpdates", "false"])?;
        fetch(&["fetch", "origin"])?;
        assert_eq!(target()?, b"refs/remotes/origin/main\n");
        assert!(
            !git_command(root)
                .args(["reflog", "exists", name])
                .output()?
                .status
                .success()
        );
        git(root, &["config", "core.logAllRefUpdates", "true"])?;
        git(root, &["symbolic-ref", name, "refs/remotes/origin/other"])?;
        fetch(&["fetch", "origin"])?;
        assert_eq!(target()?, b"refs/remotes/origin/other\n");
        git(
            root,
            &["config", "remote.origin.followRemoteHEAD", "always"],
        )?;
        fetch(&["fetch", "origin"])?;
        assert_eq!(target()?, b"refs/remotes/origin/main\n");
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn remote_head_plan_does_not_overwrite_a_competing_ref() -> Result {
    use crate::lifecycle_support::crash::Paused;
    let upstream = fixture("sha1")?;
    let head = "refs/remotes/origin/HEAD";
    for format in ["files", "reftable"] {
        for change_target in [false, true] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(
                root,
                &["init", "-qb", "main", &format!("--ref-format={format}")],
            )?;
            git(
                root,
                &[
                    "remote",
                    "add",
                    "origin",
                    upstream.path().to_str().ok_or("path")?,
                ],
            )?;
            let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
            command.current_dir(root).args(["fetch", "origin"]);
            let paused = Paused::spawn(&mut command, "transport.remote-head-planned")?;
            if change_target {
                git(root, &["update-ref", "-d", "refs/remotes/origin/main"])?;
                assert!(!paused.release()?.status.success());
                assert!(
                    !git_command(root)
                        .args(["symbolic-ref", "-q", head])
                        .output()?
                        .status
                        .success()
                );
            } else {
                git(root, &["symbolic-ref", head, "refs/remotes/origin/other"])?;
                assert!(paused.release()?.status.success());
                assert_eq!(
                    git(root, &["symbolic-ref", head])?.stdout,
                    b"refs/remotes/origin/other\n"
                );
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn limited() -> std::process::Command {
    let mut child = std::process::Command::new("sh");
    child.args([
        "-c",
        r#"ulimit -n 64 && exec "$@""#,
        "low-fd",
        env!("CARGO_BIN_EXE_rgit"),
    ]);
    child
}

#[cfg(unix)]
#[test]
fn filtered_clone_batches_private_ref_locks() -> Result {
    let dir = fixture("sha1")?;
    let root = dir.path();
    git(root, &["config", "uploadpack.allowFilter", "true"])?;
    let oid = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
    for i in 0..300 {
        fs::write(root.join(format!(".git/refs/heads/topic-{i}")), &oid)?;
    }
    let dest = tempfile::tempdir()?;
    let copy = dest.path().join("copy");
    let out = limited()
        .args(["clone", "--filter=blob:none"])
        .arg(format!("file://{}", root.display()))
        .arg(&copy)
        .output()?;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        fs::read(copy.join("file.txt"))?,
        fs::read(root.join("file.txt"))?
    );
    assert_eq!(
        git(&copy, &["rev-parse", "origin/topic-299"])?.stdout,
        oid.as_bytes()
    );
    git(&copy, &["fsck", "--strict"])?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn batch_reader_reopens_evicted_packs() -> Result {
    use std::io::Write;
    use std::process::Stdio;
    let dir = fixture("sha1")?;
    let root = dir.path();
    let mut ids = Vec::new();
    for n in 0..72 {
        fs::write(root.join("new"), n.to_string())?;
        let id = git(root, &["hash-object", "-w", "new"])?.stdout;
        let mut pack = git_command(root)
            .args(["pack-objects", "-q", ".git/objects/pack/pack"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        pack.stdin.take().ok_or("pack input")?.write_all(&id)?;
        assert!(pack.wait()?.success());
        ids.extend_from_slice(&id);
    }
    git(root, &["prune-packed"])?;
    let mut child = limited()
        .current_dir(root)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("batch input")?
        .write_all(&ids.repeat(2))?;
    let out = child.wait_with_output()?;
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8(out.stdout)?.lines().count(), 288);
    Ok(())
}
