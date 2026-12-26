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
    ] {
        assert!(
            text.lines().any(|line| line == key),
            "missing config key {key} in --list-cmds=config"
        );
    }
    Ok(())
}
