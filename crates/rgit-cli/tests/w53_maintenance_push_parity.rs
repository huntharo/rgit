//! PWR-993 [W53-3]: CLI differential parity, failpoint/DST crash recovery, and
//! C Git interoperability tests for:
//! 1. Stale commit-graph recovery parity in `rgit gc` (single & split chains).
//! 2. Atomic multi-ref local push receiver reflogs (files & reftable, SHA-1 & SHA-256).
//! 3. `commit-graph write` (`--stdin-packs`, `--stdin-commits`, `--append`).
//! 4. `repack` (`--max-pack-size`, `--keep-pack`, `--pack-kept-objects`).

#[allow(unused_imports)]
use crate::support;

use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use support::{Result, git, git_command, rgit};

const HASHES: [&str; 2] = ["sha1", "sha256"];
const BACKENDS: [&str; 2] = ["files", "reftable"];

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

fn init_repo(hash: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main", "--object-format", hash])?;
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "maintenance.auto", "false"])?;
    git(root, &["config", "core.fsync", "none"])?;
    fs::write(root.join("a.txt"), b"initial\n")?;
    git(root, &["add", "a.txt"])?;
    git(root, &["commit", "-qm", "c1"])?;
    Ok(dir)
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
    out.sort_unstable();
    Ok(out)
}

fn git_stdout(root: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(git(root, args)?.stdout)?)
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str().ok_or_else(|| "non-UTF-8 path".into())
}

fn pack_oids(root: &Path, pack: &Path) -> Result<BTreeSet<String>> {
    let out = git_stdout(root, &["verify-pack", "-v", path_str(pack)?])?;
    let mut ids = BTreeSet::new();
    for line in out.lines() {
        if let Some(first) = line.split_whitespace().next()
            && (first.len() == 40 || first.len() == 64)
            && first.bytes().all(|b| b.is_ascii_hexdigit())
        {
            ids.insert(first.to_owned());
        }
    }
    Ok(ids)
}

fn deterministic_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut s = seed ^ 0x9e37_79b9_7f4a_7c15;
    let mut buf = Vec::with_capacity(len);
    while buf.len() < len {
        s = s.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        buf.extend_from_slice(&z.to_le_bytes());
    }
    buf.truncate(len);
    buf
}

fn remove_loose(root: &Path, oid: &str) -> Result {
    let path = root.join(".git/objects").join(&oid[..2]).join(&oid[2..]);
    let mut perms = fs::metadata(&path)?.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    fs::set_permissions(&path, perms)?;
    fs::remove_file(&path)?;
    Ok(())
}

fn remove_locks(dir: &Path) -> Result {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            remove_locks(&path)?;
        } else if path.extension().is_some_and(|e| e == "lock") {
            let _ = fs::remove_file(&path);
        }
    }
    Ok(())
}

fn has_locks(dir: &Path) -> Result<bool> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            if has_locks(&path)? {
                return Ok(true);
            }
        } else if path.extension().is_some_and(|e| e == "lock") {
            return Ok(true);
        }
    }
    Ok(false)
}

fn setup_stale_cg_fixture(hash: &str, split: bool) -> Result<(tempfile::TempDir, String)> {
    let dir = init_repo(hash)?;
    let root = dir.path();
    git(root, &["checkout", "-qb", "tmp"])?;
    fs::write(root.join("a.txt"), b"c2\n")?;
    git(root, &["commit", "-qam", "c2"])?;
    let c2 = git_stdout(root, &["rev-parse", "HEAD"])?.trim().to_owned();
    fs::write(root.join("a.txt"), b"c3\n")?;
    git(root, &["commit", "-qam", "c3"])?;
    if split {
        git(
            root,
            &["commit-graph", "write", "--reachable", "--split=no-merge"],
        )?;
        fs::write(root.join("a.txt"), b"c4\n")?;
        git(root, &["commit", "-qam", "c4"])?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--split=no-merge"],
        )?;
    } else {
        git(root, &["commit-graph", "write", "--reachable"])?;
    }
    git(root, &["checkout", "-q", "main"])?;
    git(root, &["branch", "-D", "tmp"])?;
    git(root, &["reflog", "expire", "--expire=all", "--all"])?;
    remove_loose(root, &c2)?;
    Ok((dir, c2))
}

/// Differential CLI test matching C Git's stale commit-graph `gc` failure
/// (exit 128 + `unable to read <oid>`) and full `commit-graph write --reachable`
/// recovery across single & split commit-graphs and SHA-1 & SHA-256.
#[test]
fn cli_stale_commit_graph_gc_matches_c_git_and_recovers() -> Result {
    for hash in HASHES {
        for split in [false, true] {
            let (ours_dir, c2_ours) = setup_stale_cg_fixture(hash, split)?;
            let (theirs_dir, c2_theirs) = setup_stale_cg_fixture(hash, split)?;
            let ours = ours_dir.path();
            let theirs = theirs_dir.path();

            let git_gc = git_command(theirs).args(["gc"]).output()?;
            let rgit_gc = rgit(ours, &["gc"])?;

            assert_eq!(git_gc.status.code(), Some(128), "{hash} split={split}");
            assert_eq!(rgit_gc.status.code(), Some(128), "{hash} split={split}");
            assert!(
                String::from_utf8_lossy(&git_gc.stderr)
                    .contains(&format!("unable to read {c2_theirs}")),
                "{hash} split={split}: git stderr={}",
                String::from_utf8_lossy(&git_gc.stderr)
            );
            assert!(
                String::from_utf8_lossy(&rgit_gc.stderr)
                    .contains(&format!("unable to read {c2_ours}")),
                "{hash} split={split}: rgit stderr={}",
                String::from_utf8_lossy(&rgit_gc.stderr)
            );

            // `commit-graph verify` exits 1 on both before repair.
            let git_v = git_command(theirs)
                .args(["commit-graph", "verify"])
                .output()?;
            let rgit_v = rgit(ours, &["commit-graph", "verify"])?;
            assert_eq!(git_v.status.code(), Some(1));
            assert_eq!(rgit_v.status.code(), Some(1));

            // Repair via `commit-graph write --reachable` and compare resulting graph bytes & verify!
            git(theirs, &["commit-graph", "write", "--reachable"])?;
            ok(ours, &["commit-graph", "write", "--reachable"])?;
            ok(ours, &["commit-graph", "verify"])?;
            git(ours, &["commit-graph", "verify"])?;
            // Both repos have identical commits/timestamps, so single commit-graph bytes match!
            let ours_cg = fs::read(ours.join(".git/objects/info/commit-graph"))?;
            let theirs_cg = fs::read(theirs.join(".git/objects/info/commit-graph"))?;
            assert_eq!(
                ours_cg, theirs_cg,
                "{hash} split={split}: recovered commit-graph bytes diverged from C Git"
            );

            // Subsequent `gc` now succeeds cleanly.
            ok(ours, &["gc"])?;
            git(ours, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

/// REQ-OBJ-998: Atomic multi-ref local pushes emit exact Git-compatible receiver
/// reflog entries across SHA-1/SHA-256, files/reftable, bare/non-bare, and all
/// `core.logAllRefUpdates` modes, and roll back cleanly on atomic rejection.
#[test]
fn cli_atomic_multi_ref_local_push_reflogs_parity() -> Result {
    let reflog_lines = |repo: &Path, refname: &str| -> Result<Vec<String>> {
        let out = git_command(repo)
            .args(["reflog", "show", "--format=%H %gs %cn <%ce>", refname])
            .output()?;
        if !out.status.success() {
            return Ok(Vec::new());
        }
        Ok(String::from_utf8(out.stdout)?
            .lines()
            .map(str::to_owned)
            .collect())
    };

    for hash in HASHES {
        for backend in BACKENDS {
            for (bare, log_cfg) in [
                (false, None),
                (false, Some("false")),
                (false, Some("always")),
                (true, None),
                (true, Some("true")),
                (true, Some("always")),
            ] {
                let dir = tempfile::tempdir()?;
                let src = dir.path().join("src");
                let ours = dir.path().join("ours");
                let theirs = dir.path().join("theirs");
                fs::create_dir_all(&src)?;
                fs::create_dir_all(&ours)?;
                fs::create_dir_all(&theirs)?;

                git(&src, &["init", "-qb", "main", "--object-format", hash])?;
                fs::write(src.join("f.txt"), b"v1\n")?;
                git(&src, &["add", "f.txt"])?;
                git(&src, &["commit", "-qm", "c1"])?;
                let c1 = git_stdout(&src, &["rev-parse", "HEAD"])?.trim().to_owned();
                git(&src, &["branch", "b1"])?;
                git(&src, &["branch", "b2"])?;
                git(&src, &["tag", "t1"])?;

                for dst in [&ours, &theirs] {
                    let mut init_args = vec![
                        "init",
                        "-q",
                        "-b",
                        "main",
                        "--object-format",
                        hash,
                        "--ref-format",
                        backend,
                    ];
                    if bare {
                        init_args.push("--bare");
                    }
                    git(dst, &init_args)?;
                    if let Some(val) = log_cfg {
                        git(dst, &["config", "core.logAllRefUpdates", val])?;
                    }
                }

                // 1. Atomic multi-ref create: b1, b2, t1.
                let specs = [
                    "refs/heads/b1:refs/heads/b1",
                    "refs/heads/b2:refs/heads/b2",
                    "refs/tags/t1:refs/tags/t1",
                ];
                let ours_str = path_str(&ours)?;
                let theirs_str = path_str(&theirs)?;
                let rgit_out = rgit_cmd(&src)
                    .args(["push", "--atomic", ours_str])
                    .args(specs)
                    .output()?;
                assert!(
                    rgit_out.status.success(),
                    "{hash}/{backend} bare={bare} cfg={log_cfg:?}: {}",
                    String::from_utf8_lossy(&rgit_out.stderr)
                );
                git(
                    &src,
                    &["push", "--atomic", theirs_str, specs[0], specs[1], specs[2]],
                )?;

                for r in ["refs/heads/b1", "refs/heads/b2", "refs/tags/t1"] {
                    assert_eq!(
                        reflog_lines(&ours, r)?,
                        reflog_lines(&theirs, r)?,
                        "{hash}/{backend} bare={bare} cfg={log_cfg:?} after create {r}"
                    );
                }

                // 2. Atomic multi-ref update b1 + delete b2.
                fs::write(src.join("f.txt"), b"v2\n")?;
                git(&src, &["commit", "-qam", "c2"])?;
                let c2 = git_stdout(&src, &["rev-parse", "HEAD"])?.trim().to_owned();
                git(&src, &["branch", "-f", "b1", &c2])?;

                let rgit_out2 = rgit_cmd(&src)
                    .args([
                        "push",
                        "--atomic",
                        ours_str,
                        "refs/heads/b1:refs/heads/b1",
                        ":refs/heads/b2",
                    ])
                    .output()?;
                assert!(
                    rgit_out2.status.success(),
                    "{hash}/{backend} bare={bare} cfg={log_cfg:?} push2: {}",
                    String::from_utf8_lossy(&rgit_out2.stderr)
                );
                git(
                    &src,
                    &[
                        "push",
                        "--atomic",
                        theirs_str,
                        "refs/heads/b1:refs/heads/b1",
                        ":refs/heads/b2",
                    ],
                )?;

                for r in ["refs/heads/b1", "refs/heads/b2", "refs/tags/t1"] {
                    assert_eq!(
                        reflog_lines(&ours, r)?,
                        reflog_lines(&theirs, r)?,
                        "{hash}/{backend} bare={bare} cfg={log_cfg:?} after update+delete {r}"
                    );
                }

                // 3. Rejected atomic multi-ref push (non-ff on b1, valid create on b3)
                // must NOT mutate any ref OR any reflog!
                let before_b1_log = reflog_lines(&ours, "refs/heads/b1")?;
                git(&src, &["branch", "-f", "b1", &c1])?;
                git(&src, &["branch", "b3", &c2])?;
                let rejected = rgit_cmd(&src)
                    .args([
                        "push",
                        "--atomic",
                        ours_str,
                        "refs/heads/b1:refs/heads/b1",
                        "refs/heads/b3:refs/heads/b3",
                    ])
                    .output()?;
                assert!(!rejected.status.success());
                assert_eq!(reflog_lines(&ours, "refs/heads/b1")?, before_b1_log);
                assert!(reflog_lines(&ours, "refs/heads/b3")?.is_empty());
                git(&ours, &["fsck", "--strict"])?;
            }
        }
    }

    // Pre-existing log file on bare files receiver with `core.logAllRefUpdates=false`
    // is still appended to on atomic push, matching C Git.
    let dir = tempfile::tempdir()?;
    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    fs::create_dir_all(&src)?;
    fs::create_dir_all(&dst)?;
    git(&src, &["init", "-qb", "main"])?;
    fs::write(src.join("f.txt"), b"x\n")?;
    git(&src, &["add", "f.txt"])?;
    git(&src, &["commit", "-qm", "c1"])?;
    git(&src, &["branch", "b1"])?;
    git(&src, &["branch", "b2"])?;
    git(&dst, &["init", "-q", "--bare", "-b", "main"])?;
    git(&dst, &["config", "core.logAllRefUpdates", "false"])?;
    fs::create_dir_all(dst.join("logs/refs/heads"))?;
    fs::write(dst.join("logs/refs/heads/b1"), b"")?;

    let out = rgit_cmd(&src)
        .args([
            "push",
            "--atomic",
            path_str(&dst)?,
            "refs/heads/b1:refs/heads/b1",
            "refs/heads/b2:refs/heads/b2",
        ])
        .output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let b1_log = fs::read_to_string(dst.join("logs/refs/heads/b1"))?;
    assert!(
        b1_log.contains("\tpush\n"),
        "expected push reflog: {b1_log:?}"
    );
    assert!(!dst.join("logs/refs/heads/b2").exists());
    Ok(())
}

/// Deterministic failpoint simulation for atomic multi-ref local files push
/// reflogs: verifies ADR-0003 fail-closed rollback before publication, zero
/// stale locks on handled errors, and clean retry convergence.
#[test]
fn cli_atomic_multi_ref_local_push_reflogs_dst_failpoints() -> Result {
    if !cfg!(feature = "failpoints") {
        return Ok(());
    }
    const POINTS: [&str; 4] = [
        "transport.refs-locked",
        "transport.atomic-packed-prepared",
        "transport.ref-logged",
        "transport.push-before-refs",
    ];
    for hash in HASHES {
        for point in POINTS {
            for action in ["error", "abort"] {
                let dir = tempfile::tempdir()?;
                let src = dir.path().join("src");
                let dst = dir.path().join("dst");
                fs::create_dir_all(&src)?;
                fs::create_dir_all(&dst)?;
                git(&src, &["init", "-qb", "main", "--object-format", hash])?;
                git(
                    &dst,
                    &[
                        "init",
                        "-q",
                        "--bare",
                        "-b",
                        "main",
                        "--object-format",
                        hash,
                        "--ref-format",
                        "files",
                    ],
                )?;
                git(&dst, &["config", "core.logAllRefUpdates", "true"])?;

                fs::write(src.join("f.txt"), b"v1\n")?;
                git(&src, &["add", "f.txt"])?;
                git(&src, &["commit", "-qm", "c1"])?;
                git(&src, &["branch", "b1"])?;
                git(&src, &["branch", "b2"])?;
                // Seed loose refs on dst so `atomic-packed-prepared` actually fires.
                let dst_str = path_str(&dst)?;
                git(
                    &src,
                    &[
                        "push",
                        dst_str,
                        "refs/heads/b1:refs/heads/b1",
                        "refs/heads/b2:refs/heads/b2",
                    ],
                )?;
                let refs_before = git_stdout(&dst, &["for-each-ref"])?;
                let b1_log_before = fs::read_to_string(dst.join("logs/refs/heads/b1"))?;
                let b2_log_before = fs::read_to_string(dst.join("logs/refs/heads/b2"))?;

                fs::write(src.join("f.txt"), b"v2\n")?;
                git(&src, &["commit", "-qam", "c2"])?;
                git(&src, &["branch", "-f", "b1", "HEAD"])?;
                git(&src, &["branch", "-f", "b2", "HEAD"])?;

                let out = rgit_cmd(&src)
                    .env("RGIT_FAILPOINT", format!("{point}:{action}"))
                    .args([
                        "push",
                        "--atomic",
                        dst_str,
                        "refs/heads/b1:refs/heads/b1",
                        "refs/heads/b2:refs/heads/b2",
                    ])
                    .output()?;
                assert!(
                    !out.status.success(),
                    "{hash} {point}:{action} unexpectedly succeeded"
                );
                if action == "error" {
                    assert!(
                        !has_locks(&dst)?,
                        "{hash} {point}:{action} left stale lock files"
                    );
                } else {
                    remove_locks(&dst)?;
                }

                // Refs are wholly old (never partially published).
                assert_eq!(
                    git_stdout(&dst, &["for-each-ref"])?,
                    refs_before,
                    "{hash} {point}:{action} mutated refs"
                );
                // Before `transport.ref-logged`, reflogs MUST remain 100% unchanged!
                if point != "transport.ref-logged" {
                    assert_eq!(
                        fs::read_to_string(dst.join("logs/refs/heads/b1"))?,
                        b1_log_before,
                        "{hash} {point}:{action} leaked b1 reflog"
                    );
                    assert_eq!(
                        fs::read_to_string(dst.join("logs/refs/heads/b2"))?,
                        b2_log_before,
                        "{hash} {point}:{action} leaked b2 reflog"
                    );
                }
                git(&dst, &["fsck", "--strict"])?;

                // Clean retry succeeds and publishes both refs and reflogs.
                let retry = rgit_cmd(&src)
                    .args([
                        "push",
                        "--atomic",
                        dst_str,
                        "refs/heads/b1:refs/heads/b1",
                        "refs/heads/b2:refs/heads/b2",
                    ])
                    .output()?;
                assert!(
                    retry.status.success(),
                    "{hash} {point}:{action} retry failed: {}",
                    String::from_utf8_lossy(&retry.stderr)
                );
                let b1_after = fs::read_to_string(dst.join("logs/refs/heads/b1"))?;
                let b2_after = fs::read_to_string(dst.join("logs/refs/heads/b2"))?;
                assert!(b1_after.lines().count() >= 2);
                assert!(b2_after.lines().count() >= 2);
                git(&dst, &["fsck", "--strict"])?;
            }
        }
    }
    Ok(())
}

/// CLI differential test for `rgit commit-graph write` with `--stdin-packs`,
/// `--stdin-commits`, `--append`, `--split`, `--changed-paths`, and mutual
/// exclusion errors across SHA-1 and SHA-256.
#[test]
fn cli_commit_graph_write_flags_differential_parity() -> Result {
    for hash in HASHES {
        let dir = init_repo(hash)?;
        let root = dir.path();
        let mut commits = vec![git_stdout(root, &["rev-parse", "HEAD"])?.trim().to_owned()];
        for i in 1..=3 {
            fs::write(root.join(format!("f{i}.txt")), format!("content-{i}\n"))?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", &format!("c{i}")])?;
            commits.push(git_stdout(root, &["rev-parse", "HEAD"])?.trim().to_owned());
            if i == 1 {
                git(root, &["repack", "-dq"])?;
            }
        }
        git(root, &["repack", "-dq"])?;
        let idxs: Vec<String> = pack_ext(root, "idx")?
            .into_iter()
            .map(|p| {
                p.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .ok_or_else(|| "missing idx name".into())
            })
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(idxs.len(), 2, "{hash}");

        // Mutual exclusion check matches Git's error message.
        let conflict = pipe_rgit(
            root,
            &["commit-graph", "write", "--reachable", "--stdin-packs"],
            b"",
        )?;
        assert_eq!(conflict.status.code(), Some(128));
        assert!(
            String::from_utf8_lossy(&conflict.stderr).contains("use at most one of"),
            "{}",
            String::from_utf8_lossy(&conflict.stderr)
        );

        // `--stdin-packs` with pack 0, then `--stdin-packs --append --changed-paths` with pack 1.
        let p0 = pipe_rgit(
            root,
            &["commit-graph", "write", "--stdin-packs"],
            format!("{}\n", idxs[0]).as_bytes(),
        )?;
        assert!(
            p0.status.success(),
            "{}",
            String::from_utf8_lossy(&p0.stderr)
        );
        git(root, &["commit-graph", "verify"])?;

        let p1 = pipe_rgit(
            root,
            &[
                "commit-graph",
                "write",
                "--stdin-packs",
                "--append",
                "--changed-paths",
            ],
            format!("{}\n", idxs[1]).as_bytes(),
        )?;
        assert!(
            p1.status.success(),
            "{}",
            String::from_utf8_lossy(&p1.stderr)
        );
        git(root, &["commit-graph", "verify"])?;
        ok(root, &["commit-graph", "verify"])?;

        // `--stdin-commits --split=no-merge --changed-paths`, then `--stdin-commits --append --split=replace`.
        fs::remove_file(root.join(".git/objects/info/commit-graph"))?;
        let s0 = pipe_rgit(
            root,
            &[
                "commit-graph",
                "write",
                "--stdin-commits",
                "--split=no-merge",
                "--changed-paths",
            ],
            format!("{}\n", commits[1]).as_bytes(),
        )?;
        assert!(
            s0.status.success(),
            "{}",
            String::from_utf8_lossy(&s0.stderr)
        );
        git(root, &["commit-graph", "verify"])?;

        let s1 = pipe_rgit(
            root,
            &[
                "commit-graph",
                "write",
                "--stdin-commits",
                "--append",
                "--split=replace",
                "--changed-paths",
            ],
            format!("{}\n", commits[3]).as_bytes(),
        )?;
        assert!(
            s1.status.success(),
            "{}",
            String::from_utf8_lossy(&s1.stderr)
        );
        git(root, &["commit-graph", "verify"])?;
        ok(root, &["commit-graph", "verify"])?;

        // Invalid OID on `--stdin-commits` fails cleanly.
        let bad = pipe_rgit(
            root,
            &["commit-graph", "write", "--stdin-commits"],
            b"not-a-hex-oid\n",
        )?;
        assert!(!bad.status.success());
        assert!(
            String::from_utf8_lossy(&bad.stderr).contains("unexpected non-hex object ID"),
            "{}",
            String::from_utf8_lossy(&bad.stderr)
        );
    }
    Ok(())
}

/// REQ-OBJ-999: `repack` supports `--max-pack-size=<n>`, `--keep-pack=<name>`,
/// and `--pack-kept-objects`, producing valid split packs and preserving kept
/// packs intact with `git fsck --strict` and `git verify-pack` parity.
#[test]
fn cli_repack_max_pack_size_and_keep_pack_parity() -> Result {
    for hash in HASHES {
        let dir = init_repo(hash)?;
        let root = dir.path();

        // Create 4 commits with 800 KiB incompressible blobs (~3.2 MiB total).
        for i in 0..4 {
            fs::write(
                root.join(format!("rand{i}.bin")),
                deterministic_bytes(42 + i as u64, 800_000),
            )?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", &format!("r{i}")])?;
        }

        // 1. `--max-pack-size=1m` splits into multiple packs <= 1 MiB, all verified by C Git.
        ok(root, &["repack", "-ad", "--max-pack-size=1m"])?;
        let packs = pack_ext(root, "pack")?;
        assert!(
            packs.len() >= 4,
            "{hash}: expected >= 4 split packs, got {}",
            packs.len()
        );
        for pack in &packs {
            let len = fs::metadata(pack)?.len();
            assert!(
                len <= 1024 * 1024,
                "{hash}: {} exceeded 1 MiB ({len})",
                pack.display()
            );
            assert!(pack.with_extension("idx").exists(), "{hash}: missing .idx");
            git(root, &["verify-pack", path_str(pack)?])?;
        }
        git(root, &["fsck", "--strict"])?;

        // 2. `<1m` emits Git's minimum pack size warning and clamps to 1 MiB.
        let warn_out = ok(root, &["repack", "-ad", "--max-pack-size=100k"])?;
        assert!(
            String::from_utf8_lossy(&warn_out.stderr).contains("minimum pack size limit is 1 MiB"),
            "{hash}: stderr={}",
            String::from_utf8_lossy(&warn_out.stderr)
        );

        // 3. `-adb --max-pack-size=1m` disables single-pack bitmap, while `-admb` writes MIDX bitmap.
        ok(root, &["repack", "-adb", "--max-pack-size=1m"])?;
        assert!(
            pack_ext(root, "bitmap")?.is_empty(),
            "{hash}: unexpected pack bitmap"
        );
        ok(root, &["repack", "-admb", "--max-pack-size=1m"])?;
        assert_eq!(
            pack_ext(root, "bitmap")?.len(),
            1,
            "{hash}: expected MIDX bitmap"
        );
        git(root, &["multi-pack-index", "verify"])?;

        // 4. `--keep-pack=<pack-name>` preserves kept pack intact without duplicating its objects.
        let current_packs = pack_ext(root, "pack")?;
        let kept_pack = current_packs[0].clone();
        let kept_name = kept_pack
            .file_name()
            .ok_or("missing kept pack name")?
            .to_string_lossy()
            .into_owned();
        let kept_oids = pack_oids(root, &kept_pack)?;
        ok(
            root,
            &["repack", "-ad", &format!("--keep-pack={kept_name}")],
        )?;
        assert!(kept_pack.exists(), "{hash}: kept pack removed");
        let after_packs = pack_ext(root, "pack")?;
        assert_eq!(
            after_packs.len(),
            2,
            "{hash}: expected kept pack + 1 consolidated pack"
        );
        let other = after_packs
            .iter()
            .find(|p| **p != kept_pack)
            .ok_or("missing consolidated pack")?;
        let other_oids = pack_oids(root, other)?;
        assert!(
            kept_oids.is_disjoint(&other_oids),
            "{hash}: kept pack objects duplicated into new pack"
        );
        git(root, &["fsck", "--strict"])?;

        // 5. `.keep` file (without MIDX): `-adb --max-pack-size=1m` disables single-pack bitmaps
        // AND must NOT implicitly duplicate `.keep` objects, whereas explicit `--pack-kept-objects`
        // DOES pack them!
        for entry in fs::read_dir(root.join(".git/objects/pack"))? {
            let path = entry?.path();
            if path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("multi-pack-index"))
            {
                fs::remove_file(path)?;
            }
        }
        fs::write(kept_pack.with_extension("keep"), b"keep me\n")?;
        ok(root, &["repack", "-adb", "--max-pack-size=1m"])?;
        assert!(kept_pack.exists(), "{hash}: .keep pack deleted");
        assert!(
            pack_ext(root, "bitmap")?.is_empty(),
            "{hash}: unexpected single-pack bitmap on split repack"
        );
        for pack in pack_ext(root, "pack")? {
            if pack != kept_pack {
                assert!(
                    kept_oids.is_disjoint(&pack_oids(root, &pack)?),
                    "{hash}: disabled single-pack bitmap still duplicated .keep pack objects"
                );
            }
        }
        ok(root, &["repack", "-ad", "--pack-kept-objects"])?;
        assert!(kept_pack.exists(), "{hash}: .keep pack deleted");
        let after_pack_kept = pack_ext(root, "pack")?;
        let consolidated = after_pack_kept
            .iter()
            .find(|p| **p != kept_pack)
            .ok_or("missing consolidated pack after --pack-kept-objects")?;
        let consolidated_oids = pack_oids(root, consolidated)?;
        assert!(
            kept_oids.is_subset(&consolidated_oids),
            "{hash}: --pack-kept-objects did not include .keep pack objects"
        );
        fs::remove_file(kept_pack.with_extension("keep"))?;

        // 6. Single blob > 1 MiB still gets its own valid 1-object pack with `--max-pack-size=1m`.
        fs::write(root.join("huge.bin"), deterministic_bytes(999, 1_500_000))?;
        git(root, &["add", "huge.bin"])?;
        git(root, &["commit", "-qm", "huge"])?;
        ok(root, &["repack", "-ad", "--max-pack-size=1m"])?;
        let huge_packs = pack_ext(root, "pack")?;
        let mut oversized = Vec::new();
        for p in &huge_packs {
            if fs::metadata(p)?.len() > 1024 * 1024 {
                oversized.push(p);
            }
        }
        assert_eq!(
            oversized.len(),
            1,
            "{hash}: expected exactly 1 oversized 1-object pack"
        );
        assert_eq!(pack_oids(root, oversized[0])?.len(), 1, "{hash}");
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

/// Failpoint recovery for split `repack -ad --max-pack-size=1m --write-midx`.
#[test]
fn cli_repack_max_pack_size_failpoint_recovery() -> Result {
    if !cfg!(feature = "failpoints") {
        return Ok(());
    }
    for point in [
        "maintenance.temp-pack-synced",
        "maintenance.pack-before-index",
        "maintenance.before-midx",
        "maintenance.before-retire",
    ] {
        let dir = init_repo("sha1")?;
        let root = dir.path();
        for i in 0..3 {
            fs::write(
                root.join(format!("b{i}.bin")),
                deterministic_bytes(700 + i as u64, 700_000),
            )?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", &format!("b{i}")])?;
        }
        // Seed an existing pack so `maintenance.before-retire` exercises pack retirement.
        git(root, &["repack", "-adq"])?;
        let fail = rgit_cmd(root)
            .env("RGIT_FAILPOINT", format!("{point}:error"))
            .args(["repack", "-ad", "--max-pack-size=1m", "--write-midx"])
            .output()?;
        assert!(!fail.status.success(), "{point} unexpectedly succeeded");
        assert!(!has_locks(&root.join(".git"))?, "{point} left lock file");
        git(root, &["fsck", "--strict"])?;

        // Retry converges cleanly to split packs + valid MIDX.
        ok(
            root,
            &["repack", "-ad", "--max-pack-size=1m", "--write-midx"],
        )?;
        git(root, &["multi-pack-index", "verify"])?;
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}
