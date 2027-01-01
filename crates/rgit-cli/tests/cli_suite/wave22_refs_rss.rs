//! Wave 22 Lane 4 CLI end-to-end Git-parity & contention regression tests.
#![forbid(unsafe_code)]

use crate::support::{Result, git, git_command};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::{Arc, Barrier},
    thread,
};

fn rgit_cmd(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    cmd
}

fn rgit_ok(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = rgit_cmd(root).args(args).output()?;
    assert!(
        out.status.success(),
        "rgit {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn bulk_refs(root: &Path, lines: &str) -> Result {
    let mut child = git_command(root)
        .args(["update-ref", "--stdin"])
        .stdin(Stdio::piped())
        .spawn()?;
    {
        let stdin = child.stdin.as_mut().ok_or("stdin")?;
        stdin.write_all(lines.as_bytes())?;
    }
    assert!(child.wait()?.success());
    Ok(())
}

#[test]
fn cli_files_contention_and_head_lock_parity_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
        git(root, &["config", "user.name", "Wave22"])?;
        git(root, &["config", "user.email", "wave22@example.invalid"])?;
        git(root, &["commit", "--allow-empty", "-qm", "init"])?;
        let oid = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
            .trim()
            .to_owned();
        let zero = "0".repeat(oid.len());

        let mut create = String::new();
        for i in 0..800 {
            create.push_str(&format!("create refs/heads/b_{i:04} {oid}\n"));
        }
        bulk_refs(root, &create)?;
        git(root, &["pack-refs", "--all"])?;
        let mut starts = String::new();
        for i in 0..8 {
            starts.push_str(&format!("create refs/heads/bench-start-{i} {oid}\n"));
        }
        bulk_refs(root, &starts)?;

        // 8 concurrent subprocesses x 15 CAS ops = 120 ops on default timeouts -> 0 failures.
        let barrier = Arc::new(Barrier::new(8));
        let root_buf = root.to_path_buf();
        let mut handles = Vec::new();
        for i in 0..8usize {
            let barrier = Arc::clone(&barrier);
            let path = root_buf.clone();
            let oid = oid.clone();
            let zero = zero.clone();
            handles.push(thread::spawn(move || -> std::result::Result<(), String> {
                let name = format!("refs/heads/bench-writer-{i}");
                let start = format!("refs/heads/bench-start-{i}");
                barrier.wait();
                for step in 0..15 {
                    let args: Vec<&str> = if step == 0 {
                        vec!["update-ref", "-d", &start, &oid]
                    } else if step % 2 == 1 {
                        vec!["update-ref", &name, &oid, &zero]
                    } else {
                        vec!["update-ref", "-d", &name, &oid]
                    };
                    let out = rgit_cmd(&path)
                        .args(&args)
                        .output()
                        .map_err(|e| e.to_string())?;
                    if !out.status.success() {
                        return Err(format!(
                            "writer {i} step {step}: {}",
                            String::from_utf8_lossy(&out.stderr)
                        ));
                    }
                }
                Ok(())
            }));
        }
        let mut errors = Vec::new();
        for handle in handles {
            if let Err(err) = handle.join().map_err(|_| "writer panicked")? {
                errors.push(err);
            }
        }
        assert!(
            errors.is_empty(),
            "{hash}: expected 0/120 CLI contention failures, got {}: {:?}",
            errors.len(),
            &errors[..errors.len().min(3)]
        );

        // Unrelated ref update succeeds even when HEAD.lock is held (parity with Git).
        let head_lock = root.join(".git/HEAD.lock");
        fs::write(&head_lock, b"held-by-other\n")?;
        let out = rgit_cmd(root)
            .args([
                "-c",
                "core.filesRefLockTimeout=0",
                "update-ref",
                "refs/heads/side_ok",
                &oid,
            ])
            .output()?;
        assert!(
            out.status.success(),
            "{hash}: unrelated update-ref should ignore HEAD.lock: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(fs::read(&head_lock)?, b"held-by-other\n");
        fs::remove_file(&head_lock)?;
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn cli_for_each_ref_count_and_reftable_rev_list_all_parity_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let mut init_args = vec!["init", "-q", "-b", "main", "--object-format", hash];
            if backend == "reftable" {
                init_args.extend(["--ref-format", "reftable"]);
            }
            git(root, &init_args)?;
            git(root, &["config", "user.name", "Wave22"])?;
            git(root, &["config", "user.email", "wave22@example.invalid"])?;
            git(root, &["commit", "--allow-empty", "-qm", "c1"])?;
            git(root, &["commit", "--allow-empty", "-qm", "c2"])?;
            let c1 = String::from_utf8(git(root, &["rev-parse", "HEAD~1"])?.stdout)?
                .trim()
                .to_owned();
            let c2 = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
                .trim()
                .to_owned();

            let mut create = String::new();
            for i in 0..400 {
                let oid = if i % 100 == 0 { &c1 } else { &c2 };
                create.push_str(&format!("create refs/heads/b_{i:04} {oid}\n"));
            }
            for i in 0..80 {
                create.push_str(&format!("create refs/tags/t_{i:04} {c2}\n"));
            }
            bulk_refs(root, &create)?;
            git(root, &["pack-refs", "--all"])?;
            // Add loose edge-case names on top of packed/reftable refs.
            bulk_refs(
                root,
                &format!(
                    "create refs/heads/a-1 {c2}\ncreate refs/heads/a/x {c2}\ncreate refs/heads/a0 {c2}\n"
                ),
            )?;

            for args in [
                &["for-each-ref", "--count=50"][..],
                &["for-each-ref", "--count=50", "refs/heads/"][..],
                &["for-each-ref", "--count=50", "refs/tags/"][..],
                &["for-each-ref", "--count=50", "--format=%(refname)"][..],
                &["rev-list", "--all", "--count"][..],
                &["rev-list", "--all", "--not", "HEAD~1", "--count"][..],
                &[
                    "rev-list",
                    "--exclude=refs/heads/b_0000",
                    "--all",
                    "--count",
                ][..],
            ] {
                let actual = rgit_ok(root, args)?;
                let expected = git(root, args)?.stdout;
                assert_eq!(
                    String::from_utf8_lossy(&actual),
                    String::from_utf8_lossy(&expected),
                    "{hash}/{backend} {args:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn cli_clone_large_tree_checkout_parity_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("src");
        let dst_rgit = dir.path().join("dst_rgit");
        let dst_git = dir.path().join("dst_git");
        fs::create_dir(&src)?;
        git(&src, &["init", "-q", "-b", "main", "--object-format", hash])?;
        git(&src, &["config", "user.name", "Wave22"])?;
        git(&src, &["config", "user.email", "wave22@example.invalid"])?;

        let mut fi = git_command(&src)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .spawn()?;
        {
            let w = fi.stdin.as_mut().ok_or("stdin")?;
            writeln!(
                w,
                "commit refs/heads/main\nmark :1\nauthor Wave22 <w@e> 1800000000 +0000\ncommitter Wave22 <w@e> 1800000000 +0000\ndata 4\ninit"
            )?;
            for i in 0..2_100usize {
                let body = format!("cli blob {i}\n");
                writeln!(
                    w,
                    "M 100644 inline dir{:02}/file{:04}.txt\ndata {}\n{body}",
                    i / 100,
                    i,
                    body.len()
                )?;
            }
            let big = vec![b'Q'; 4_500_000];
            writeln!(w, "M 100644 inline huge/payload.bin\ndata {}", big.len())?;
            w.write_all(&big)?;
            writeln!(w)?;
        }
        assert!(fi.wait()?.success());
        git(&src, &["repack", "-ad", "-q"])?;

        let url = crate::transport_local::file_url(&src)?;
        rgit_ok(dir.path(), &["clone", "-q", &url, "dst_rgit"])?;
        git(dir.path(), &["clone", "-q", &url, "dst_git"])?;

        assert_eq!(
            git(&dst_rgit, &["status", "--porcelain=v1"])?.stdout,
            b"",
            "{hash}: rgit clone must be clean"
        );
        assert_eq!(
            git(&dst_rgit, &["write-tree"])?.stdout,
            git(&dst_git, &["write-tree"])?.stdout,
            "{hash}: write-tree parity"
        );
        assert_eq!(
            fs::metadata(dst_rgit.join("huge/payload.bin"))?.len(),
            4_500_000,
            "{hash}: huge blob size"
        );
        git(&dst_rgit, &["fsck", "--strict"])?;
    }
    Ok(())
}
