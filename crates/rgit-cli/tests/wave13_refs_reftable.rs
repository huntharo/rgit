//! CLI black-box parity for C Git 2.56.1 multi-block tombstone reftables
//! (`PWR-1139`) and batched `update-ref --stdin` (`PWR-1137`).

use crate::support::{Result, git, git_command, rgit};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn git_supports_reftable(tmp: &Path) -> bool {
    let probe = tmp.join("reftable-probe.git");
    let ok = git_command(tmp)
        .args(["init", "-q", "--bare", "--ref-format=reftable"])
        .arg(&probe)
        .output()
        .is_ok_and(|out| out.status.success());
    let _ = fs::remove_dir_all(&probe);
    ok
}

fn run_stdin(mut cmd: Command, input: &[u8]) -> Result<Output> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing stdin")?
        .write_all(input)?;
    Ok(child.wait_with_output()?)
}

fn rgit_stdin(root: &Path, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
    run_stdin(cmd, input)
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &to)?;
        } else {
            fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

fn seed_two_commits(repo: &Path) -> Result<(String, String)> {
    let stream = concat!(
        "blob\nmark :1\ndata 4\none\n\n",
        "commit refs/heads/main\nmark :2\ncommitter Wave13 <w13@example.test> 1700000000 +0000\ndata 2\nc1\nM 100644 :1 f\n",
        "blob\nmark :3\ndata 4\ntwo\n\n",
        "commit refs/heads/main\nmark :4\ncommitter Wave13 <w13@example.test> 1700000001 +0000\ndata 2\nc2\nfrom :2\nM 100644 :3 f\n",
    );
    let out = run_stdin(
        {
            let mut c = git_command(repo);
            c.args(["fast-import", "--quiet"]);
            c
        },
        stream.as_bytes(),
    )?;
    assert!(out.status.success(), "{out:?}");
    let c2 = String::from_utf8(git(repo, &["rev-parse", "refs/heads/main"])?.stdout)?
        .trim()
        .to_owned();
    let c1 = String::from_utf8(git(repo, &["rev-parse", "refs/heads/main~1"])?.stdout)?
        .trim()
        .to_owned();
    Ok((c1, c2))
}

#[test]
fn cli_reftable_tombstone_scan_and_update_ref_stdin_match_git() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    if !git_supports_reftable(tmp.path()) {
        eprintln!("SKIP: installed git does not support --ref-format=reftable");
        return Ok(());
    }
    for fmt in ["sha1", "sha256"] {
        let base = tmp.path().join(format!("rt-base-{fmt}.git"));
        git(
            tmp.path(),
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                &format!("--object-format={fmt}"),
                "--ref-format=reftable",
                base.to_str().ok_or("utf8")?,
            ],
        )?;
        git(&base, &["config", "reftable.blockSize", "256"])?;
        let (c1, c2) = seed_two_commits(&base)?;

        // Populate 400 refs, then delete 90% to create a multi-block tombstone table.
        let mut create = String::new();
        for i in 0..400 {
            let ns = match i % 4 {
                0 => "refs/tags/t",
                1 => "refs/pull/p",
                _ => "refs/heads/b",
            };
            create.push_str(&format!("create {ns}{i:05} {c2}\n"));
        }
        let out = run_stdin(
            {
                let mut c = git_command(&base);
                c.args(["update-ref", "--stdin"]);
                c
            },
            create.as_bytes(),
        )?;
        assert!(out.status.success(), "{out:?}");

        let mut delete = String::new();
        for i in 0..400 {
            if i % 4 >= 2 && i % 10 != 0 {
                delete.push_str(&format!("delete refs/heads/b{i:05}\n"));
            }
        }
        let out = run_stdin(
            {
                let mut c = git_command(&base);
                c.args(["update-ref", "--stdin"]);
                c
            },
            delete.as_bytes(),
        )?;
        assert!(out.status.success(), "{out:?}");

        // 1. Read parity: for-each-ref, prefix scan, and rev-parse HEAD.
        for args in [
            &["for-each-ref"][..],
            &["for-each-ref", "refs/heads/"][..],
            &["rev-parse", "HEAD"][..],
        ] {
            let g = git(&base, args)?;
            let r = rgit(&base, args)?;
            assert!(r.status.success(), "rgit {args:?} failed: {r:?}");
            assert_eq!(r.stdout, g.stdout, "mismatch for {fmt} {args:?}");
        }

        // 2. Write parity: identical update-ref --stdin batch on cloned copies.
        let git_copy = tmp.path().join(format!("rt-git-{fmt}.git"));
        let rgit_copy = tmp.path().join(format!("rt-rgit-{fmt}.git"));
        copy_dir_all(&base, &git_copy)?;
        copy_dir_all(&base, &rgit_copy)?;

        let mut payload = String::from("start\n");
        for i in (0..400).filter(|i| i % 4 >= 2).take(60) {
            payload.push_str(&format!("update refs/heads/b{i:05} {c1}\n"));
        }
        payload.push_str(&format!("verify refs/heads/main {c2}\n"));
        payload.push_str("prepare\ncommit\n");

        let g_out = run_stdin(
            {
                let mut c = git_command(&git_copy);
                c.args(["update-ref", "--stdin"]);
                c
            },
            payload.as_bytes(),
        )?;
        assert!(g_out.status.success(), "{g_out:?}");

        let r_out = rgit_stdin(&rgit_copy, &["update-ref", "--stdin"], payload.as_bytes())?;
        assert!(r_out.status.success(), "{r_out:?}");
        assert_eq!(r_out.stdout, g_out.stdout);

        assert_eq!(
            git(&rgit_copy, &["for-each-ref"])?.stdout,
            git(&git_copy, &["for-each-ref"])?.stdout,
            "post-update parity mismatch for {fmt}"
        );
        git(&rgit_copy, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn cli_files_batched_update_ref_stdin_matches_git() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    for fmt in ["sha1", "sha256"] {
        let base = tmp.path().join(format!("files-base-{fmt}.git"));
        git(
            tmp.path(),
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                &format!("--object-format={fmt}"),
                base.to_str().ok_or("utf8")?,
            ],
        )?;
        let (c1, c2) = seed_two_commits(&base)?;

        let mut create = String::new();
        for i in 0..500 {
            let ns = match i % 4 {
                0 => "refs/tags/t",
                1 => "refs/pull/p",
                _ => "refs/heads/b",
            };
            create.push_str(&format!("create {ns}{i:05} {c2}\n"));
        }
        let out = run_stdin(
            {
                let mut c = git_command(&base);
                c.args(["update-ref", "--stdin"]);
                c
            },
            create.as_bytes(),
        )?;
        assert!(out.status.success(), "{out:?}");
        git(&base, &["pack-refs", "--all"])?;

        let git_copy = tmp.path().join(format!("files-git-{fmt}.git"));
        let rgit_copy = tmp.path().join(format!("files-rgit-{fmt}.git"));
        copy_dir_all(&base, &git_copy)?;
        copy_dir_all(&base, &rgit_copy)?;

        let mut payload = String::from("start\n");
        for i in (0..500).filter(|i| i % 4 >= 2).take(150) {
            payload.push_str(&format!("update refs/heads/b{i:05} {c1} {c2}\n"));
        }
        for i in (0..500).filter(|i| i % 4 == 0).take(20) {
            payload.push_str(&format!("delete refs/tags/t{i:05} {c2}\n"));
        }
        payload.push_str(&format!("create refs/heads/deep/sub/branch {c1}\n"));
        payload.push_str("prepare\ncommit\n");

        let g_out = run_stdin(
            {
                let mut c = git_command(&git_copy);
                c.args(["update-ref", "--stdin"]);
                c
            },
            payload.as_bytes(),
        )?;
        assert!(g_out.status.success(), "{g_out:?}");

        let r_out = rgit_stdin(&rgit_copy, &["update-ref", "--stdin"], payload.as_bytes())?;
        assert!(r_out.status.success(), "{r_out:?}");
        assert_eq!(r_out.stdout, g_out.stdout);

        assert_eq!(
            git(&rgit_copy, &["for-each-ref"])?.stdout,
            git(&git_copy, &["for-each-ref"])?.stdout,
            "files update-ref --stdin parity mismatch for {fmt}"
        );
        git(&rgit_copy, &["fsck", "--strict"])?;
    }
    Ok(())
}
