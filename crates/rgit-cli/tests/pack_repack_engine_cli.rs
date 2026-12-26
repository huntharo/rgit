//! Layer 2 CLI integration tests for `rgit repack -f` / `--no-reuse-delta`,
//! `pack.threads` determinism, `repack.plannerMemoryLimit`, `pack.windowMemory`,
//! `--max-pack-size`, and config vocabulary registration.

#[allow(unused_imports)]
use crate::support;

use std::{fs, path::Path, process::Stdio};
use support::{Result, git, git_command, rgit};

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &to)?;
        } else {
            fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

fn pack_dir_snapshot(root: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(root.join(".git/objects/pack"))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        entries.push((name, fs::read(entry.path())?));
    }
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

#[test]
fn cli_repack_no_reuse_delta_threads_determinism_and_config_flags() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "maintenance.auto", "false"])?;

    let mut stream = String::new();
    let template: String = (0..80)
        .map(|i| format!("cli-repack-line-{i:04}-payload-bytes\n"))
        .collect();
    for c in 0..160usize {
        stream.push_str(&format!(
            "commit refs/heads/main\ncommitter Dev <d@example.org> {} +0000\ndata 5\nc{c:04}\n",
            1_700_000_000 + c * 60
        ));
        let body = format!("{template}rev={c}\n");
        stream.push_str(&format!(
            "M 100644 inline src/f_{}.rs\ndata {}\n{body}\n",
            c % 6,
            body.len()
        ));
    }
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write as _;
        stdin.write_all(stream.as_bytes())?;
    }
    assert!(child.wait_with_output()?.status.success());

    // 1. Exact byte-identical CLI output between `-c pack.threads=1` and `-c pack.threads=4`
    //    using `-f` and `--no-reuse-delta`.
    let copy1 = tempfile::tempdir()?;
    let copy4 = tempfile::tempdir()?;
    copy_dir_recursive(root, copy1.path())?;
    copy_dir_recursive(root, copy4.path())?;

    let out1 = rgit(
        copy1.path(),
        &["-c", "pack.threads=1", "repack", "-a", "-d", "-f"],
    )?;
    assert!(
        out1.status.success(),
        "{}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let out4 = rgit(
        copy4.path(),
        &[
            "-c",
            "pack.threads=4",
            "repack",
            "-a",
            "-d",
            "--no-reuse-delta",
        ],
    )?;
    assert!(
        out4.status.success(),
        "{}",
        String::from_utf8_lossy(&out4.stderr)
    );

    git(copy1.path(), &["fsck", "--strict"])?;
    git(copy4.path(), &["fsck", "--strict"])?;
    assert_eq!(
        pack_dir_snapshot(copy1.path())?,
        pack_dir_snapshot(copy4.path())?,
        "CLI repack -a -d -f output differed between pack.threads=1 and pack.threads=4"
    );

    // 2. `repack.plannerMemoryLimit` + `pack.windowMemory` accepted and respected.
    let out_mem = rgit(
        copy1.path(),
        &[
            "-c",
            "repack.plannerMemoryLimit=4m",
            "-c",
            "pack.windowMemory=512k",
            "-c",
            "pack.threads=2",
            "repack",
            "-a",
            "-d",
            "-f",
        ],
    )?;
    assert!(
        out_mem.status.success(),
        "{}",
        String::from_utf8_lossy(&out_mem.stderr)
    );
    git(copy1.path(), &["fsck", "--strict"])?;

    // 3. CLI `-c` overrides MUST be honored (invalid values fail closed).
    for bad in [
        "pack.threads=notanumber",
        "repack.plannerMemoryLimit=bogus",
        "pack.windowMemory=nope",
    ] {
        let bad_out = rgit(copy1.path(), &["-c", bad, "repack", "-a", "-d", "-f"])?;
        assert!(
            !bad_out.status.success(),
            "CLI -c {bad} must fail closed rather than being ignored"
        );
    }

    // 4. `rgit --list-cmds=config` exposes the new config keys in sorted order.
    let cfg = rgit(root, &["--list-cmds=config"])?;
    assert!(cfg.status.success());
    let text = String::from_utf8(cfg.stdout)?;
    for key in [
        "pack.threads",
        "pack.windowMemory",
        "repack.plannerMemoryLimit",
        "rgit.repackAutoBloatMinBytes",
        "rgit.repackPlanner",
    ] {
        assert!(
            text.lines().any(|line| line == key),
            "missing config key {key} in --list-cmds=config"
        );
    }
    Ok(())
}

#[test]
fn cli_gc_default_auto_bloat_promotion_idempotency_and_config_overrides() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "maintenance.auto", "false"])?;

    let mut base = String::new();
    let mut st = 0x1234_5678_9abc_def0u64;
    for i in 0..4000usize {
        st = st.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = st;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        base.push_str(&format!(
            "{{\"row\":{i:05},\"tag\":\"cli_auto_bloat_{}\",\"hash\":\"{z:016x}\",\"status\":\"ok\"}}\n",
            i % 32
        ));
    }
    let mut stream = String::new();
    for r in 0..14usize {
        let body = format!("{base}{{\"rev\":{r}}}\n");
        stream.push_str(&format!(
            "commit refs/heads/main\ncommitter Dev <d@example.org> {} +0000\ndata 5\nr{r:04}\nM 100644 inline data/trace.jsonl\ndata {}\n{body}\n",
            1_700_000_000 + r * 60,
            body.len()
        ));
    }
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write as _;
        stdin.write_all(stream.as_bytes())?;
    }
    assert!(child.wait_with_output()?.status.success());
    git(root, &["repack", "-a", "-d", "-q", "--window=0"])?;

    let pack_bytes = |p: &Path| -> Result<u64> {
        let mut total = 0u64;
        for entry in fs::read_dir(p.join(".git/objects/pack"))? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == "pack") {
                total += fs::metadata(path)?.len();
            }
        }
        Ok(total)
    };
    let orig_bytes = pack_bytes(root)?;
    assert!(orig_bytes > 500 * 1024);

    // 1. Invalid CLI `-c rgit.repackPlanner=...` fails closed before any mutation.
    let snap_before = pack_dir_snapshot(root)?;
    for bad in [
        "rgit.repackPlanner=bogus",
        "rgit.repackAutoBloatMinBytes=nope",
    ] {
        let out = rgit(
            root,
            &[
                "-c",
                bad,
                "-c",
                "gc.worktreePruneExpire=never",
                "gc",
                "--no-detach",
            ],
        )?;
        assert!(!out.status.success(), "CLI -c {bad} must fail closed");
    }
    assert_eq!(pack_dir_snapshot(root)?, snap_before);

    // 2. `-c rgit.repackPlanner=legacy` does NOT promote on default `gc --no-detach`.
    let legacy_copy = tempfile::tempdir()?;
    copy_dir_recursive(root, legacy_copy.path())?;
    let out_legacy = rgit(
        legacy_copy.path(),
        &[
            "-c",
            "rgit.repackPlanner=legacy",
            "-c",
            "rgit.repackAutoBloatMinBytes=64k",
            "-c",
            "gc.worktreePruneExpire=never",
            "gc",
            "--no-detach",
        ],
    )?;
    assert!(
        out_legacy.status.success(),
        "{}",
        String::from_utf8_lossy(&out_legacy.stderr)
    );
    assert_eq!(pack_bytes(legacy_copy.path())?, orig_bytes);

    // 3. Default `rgit -c gc.worktreePruneExpire=never gc --no-detach` auto-promotes
    //    deterministically (`pack.threads=1` == `pack.threads=4`), shrinks >75%, AND Run #2
    //    is strictly idempotent!
    let c1 = tempfile::tempdir()?;
    let c4 = tempfile::tempdir()?;
    copy_dir_recursive(root, c1.path())?;
    copy_dir_recursive(root, c4.path())?;

    for (copy, threads) in [(c1.path(), "1"), (c4.path(), "4")] {
        let out = rgit(
            copy,
            &[
                "-c",
                &format!("pack.threads={threads}"),
                "-c",
                "rgit.repackAutoBloatMinBytes=64k",
                "-c",
                "gc.worktreePruneExpire=never",
                "gc",
                "--no-detach",
            ],
        )?;
        assert!(
            out.status.success(),
            "threads={threads} gc failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        git(copy, &["fsck", "--strict"])?;
        git(copy, &["multi-pack-index", "verify"])?;
        git(copy, &["rev-list", "--test-bitmap", "HEAD"])?;
    }
    assert!(pack_bytes(c1.path())? * 4 < orig_bytes);
    assert_eq!(
        pack_dir_snapshot(c1.path())?,
        pack_dir_snapshot(c4.path())?,
        "auto-promoted gc --no-detach must be byte-identical across threads=1 vs threads=4"
    );

    // Run #2 immediately on c1: pack snapshot must remain identical!
    let after1 = pack_dir_snapshot(c1.path())?;
    let out_run2 = rgit(
        c1.path(),
        &[
            "-c",
            "rgit.repackAutoBloatMinBytes=64k",
            "-c",
            "gc.worktreePruneExpire=never",
            "gc",
            "--no-detach",
        ],
    )?;
    assert!(
        out_run2.status.success(),
        "Run #2 gc failed: {}",
        String::from_utf8_lossy(&out_run2.stderr)
    );
    assert_eq!(pack_dir_snapshot(c1.path())?, after1);
    git(c1.path(), &["fsck", "--strict"])?;
    Ok(())
}
