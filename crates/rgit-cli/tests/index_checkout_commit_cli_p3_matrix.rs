//! PWR-715. Independent repositories for each implementation, with Git
//! reading back both indexes, commits and packs.
use crate::{
    odb_pack_gc_p0_matrix::digest,
    support::{Result, write_executable},
};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::{TempDir, tempdir};

const RGIT: &str = env!("CARGO_BIN_EXE_rgit");
const BINS: [&str; 2] = ["git", RGIT];

fn command(p: &Path, bin: &str) -> Command {
    let mut cmd = Command::new(bin);
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            cmd.env_remove(key);
        }
    }
    cmd.current_dir(p)
        .env("GIT_CONFIG_GLOBAL", p.join("no-global"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.org")
        .env("GIT_COMMITTER_EMAIL", "test@example.org")
        .env("GIT_AUTHOR_DATE", "2026-02-03T12:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-02-03T12:00:00Z")
        .env("PAGER", "cat")
        .env("GIT_PAGER", "cat")
        .env("LC_ALL", "C")
        .env("TERM", "dumb")
        .env("TZ", "UTC");
    cmd
}

fn pipe(p: &Path, bin: &str, args: &[&str], data: &[u8]) -> Result<Output> {
    if bin == RGIT {
        return crate::support::in_process(command(p, bin).args(args), data);
    }
    let mut child = command(p, bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("no stdin")?.write_all(data)?;
    Ok(child.wait_with_output()?)
}

fn ok(out: Output, args: &[&str]) -> Result<Vec<u8>> {
    assert!(out.status.success(), "{args:?} {out:?}");
    Ok(out.stdout)
}

fn run(p: &Path, bin: &str, args: &[&str]) -> Result<Vec<u8>> {
    let mut cmd = command(p, bin);
    cmd.args(args);
    let out = if bin == RGIT && !args.iter().any(|arg| arg.starts_with("--git-dir")) {
        crate::support::in_process(&cmd, &[])?
    } else {
        cmd.output()?
    };
    ok(out, args)
}

fn git(p: &Path, args: &[&str]) -> Result<Vec<u8>> {
    run(p, "git", args)
}

fn repo(hash: &str) -> Result<TempDir> {
    let temp = tempdir()?;
    let p = temp.path();
    git(p, &["init", "-q", "-b", "main", "--object-format", hash])?;
    git(p, &["config", "core.autocrlf", "false"])?;
    fs::write(p.join("note"), b"first\n")?;
    git(p, &["add", "note"])?;
    git(p, &["commit", "-qm", "base"])?;
    Ok(temp)
}

fn paired(case: impl Fn(&Path, &str) -> Result<Vec<Vec<u8>>>) -> Result {
    for hash in ["sha1", "sha256"] {
        let mut values = Vec::new();
        for bin in BINS {
            let temp = repo(hash)?;
            values.push(case(temp.path(), bin)?);
        }
        assert_eq!(values[0], values[1], "{hash}");
    }
    Ok(())
}

fn index(p: &Path) -> Result<Vec<u8>> {
    git(p, &["ls-files", "--stage", "-z"])
}

// upstream=t1008
// upstream=t1012
#[test]
fn read_tree_overlay_and_directory_transitions() -> Result {
    paired(|p, bin| {
        run(p, bin, &["read-tree", "--prefix=copy/", "HEAD"])?;
        let overlay = index(p)?;
        assert!(
            !command(p, bin)
                .args(["read-tree", "--prefix=copy/", "HEAD"])
                .output()?
                .status
                .success()
        );
        assert_eq!(overlay, index(p)?);
        git(p, &["reset", "--hard", "HEAD"])?;
        fs::remove_file(p.join("note"))?;
        fs::create_dir(p.join("note"))?;
        fs::write(p.join("note/leaf"), b"nested\n")?;
        git(p, &["add", "-A"])?;
        git(p, &["commit", "-qm", "nested"])?;
        run(p, bin, &["read-tree", "-m", "-u", "HEAD", "HEAD^"])?;
        let file = fs::read(p.join("note"))?;
        let flat = index(p)?;
        run(p, bin, &["read-tree", "-m", "-u", "HEAD^", "HEAD"])?;
        Ok(vec![
            overlay,
            flat,
            file,
            index(p)?,
            fs::read(p.join("note/leaf"))?,
        ])
    })
}

// upstream=t3002
// upstream=t3003
#[test]
fn literal_dash_and_exclusion_sources() -> Result {
    paired(|p, bin| {
        for name in ["-s", "-", "keep.tmp", "skip.tmp", "visible"] {
            fs::write(p.join(name), b"x")?;
        }
        git(p, &["add", "--", "-s", "-"])?;
        fs::write(p.join(".git/info/filter"), b"*.tmp\n!keep.tmp\n")?;
        Ok(vec![
            run(p, bin, &["ls-files", "-z", "--", "-s", "-"])?,
            run(p, bin, &["ls-files", "-o", "-X", ".git/info/filter"])?,
            run(
                p,
                bin,
                &["ls-files", "-o", "-i", "-x", "*.tmp", "-x", "!keep.tmp"],
            )?,
        ])
    })
}

// upstream=t2009
// upstream=t2014
// upstream=t2050
#[test]
fn checkout_switch_refreshes_stat_with_relative_git_dir() -> Result {
    paired(|p, bin| {
        git(p, &["checkout", "-qb", "topic"])?;
        fs::write(p.join("note"), b"other branch\n")?;
        git(p, &["commit", "-qam", "topic"])?;
        fs::create_dir(p.join("sub"))?;
        run(
            p,
            bin,
            &[
                "-C",
                "sub",
                "--git-dir=../.git",
                "--work-tree=..",
                "checkout",
                "main",
            ],
        )?;
        let debug = String::from_utf8(git(p, &["ls-files", "--debug", "note"])?)?;
        let size = debug
            .split("size: ")
            .nth(1)
            .ok_or("missing size")?
            .split_whitespace()
            .next()
            .ok_or("missing size value")?;
        let first = fs::read(p.join("note"))?;
        run(p, bin, &["switch", "topic"])?;
        let second = fs::read(p.join("note"))?;
        fs::write(p.join("note"), b"keep local edits\n")?;
        assert!(
            !command(p, bin)
                .args(["checkout", "main"])
                .output()?
                .status
                .success()
        );
        Ok(vec![
            first,
            size.as_bytes().to_vec(),
            second,
            fs::read(p.join("note"))?,
            git(p, &["symbolic-ref", "HEAD"])?,
            index(p)?,
        ])
    })
}

// upstream=t2201
// upstream=t2202
// upstream=t7062
#[test]
fn update_type_all_and_case_folding() -> Result {
    paired(|p, bin| {
        // A synthetic link entry avoids requiring symlink privileges.
        git(p, &["config", "core.symlinks", "true"])?;
        let id = String::from_utf8(git(p, &["rev-parse", "HEAD:note"])?)?;
        git(
            p,
            &["update-index", "--cacheinfo", "120000", id.trim(), "note"],
        )?;
        fs::write(p.join("fresh"), b"untracked\n")?;
        run(p, bin, &["add", "-u"])?;
        let updated = index(p)?;
        fs::remove_file(p.join("note"))?;
        run(p, bin, &["add", "--all"])?;
        let all = index(p)?;
        fs::rename(p.join("fresh"), p.join("middle"))?;
        fs::rename(p.join("middle"), p.join("Fresh"))?;
        let status = ["status", "--porcelain", "-uall"];
        git(p, &["config", "core.ignorecase", "true"])?;
        let folded = run(p, bin, &status)?;
        git(p, &["config", "core.ignorecase", "false"])?;
        let override_folded = run(
            p,
            bin,
            &[
                "-c",
                "core.ignorecase=true",
                "status",
                "--porcelain",
                "-uall",
            ],
        )?;
        assert_eq!(override_folded, folded);
        Ok(vec![updated, all, folded, run(p, bin, &status)?])
    })
}

// upstream=t7514
// upstream=t7524
#[test]
fn patch_selection_and_published_summary() -> Result {
    paired(|p, bin| {
        fs::write(p.join("part"), b"staged\n")?;
        git(p, &["add", "part"])?;
        fs::write(p.join("note"), b"accepted\n")?;
        fs::write(p.join("part"), b"declined\n")?;
        let args = ["commit", "-p", "-m", "selected"];
        ok(pipe(p, bin, &args, b"y\nn\n")?, &args)?;
        let selected = git(p, &["rev-parse", "HEAD^{tree}"])?;
        assert_eq!(git(p, &["show", "HEAD:note"])?, b"accepted\n");
        assert_eq!(git(p, &["show", "HEAD:part"])?, b"staged\n");
        let unstaged = git(p, &["diff", "--name-only"])?;
        fs::remove_file(p.join("note"))?;
        fs::write(p.join("new"), b"one\ntwo\n")?;
        git(p, &["add", "-A"])?;
        let summary = run(p, bin, &["commit", "-m", "count changes"])?;
        Ok(vec![
            selected,
            unstaged,
            summary,
            git(p, &["rev-parse", "HEAD"])?,
        ])
    })
}

// upstream=t5402
// upstream=t7113
#[test]
fn refuse_hooks_before_index_or_merge_publication() -> Result {
    for name in ["post-merge", "post-index-change"] {
        for bin in BINS {
            let temp = repo("sha1")?;
            let p = temp.path();
            let args = if name == "post-merge" {
                git(p, &["checkout", "-qb", "side"])?;
                fs::write(p.join("note"), b"incoming\n")?;
                git(p, &["commit", "-qam", "incoming"])?;
                git(p, &["checkout", "-q", "main"])?;
                ["merge", "side"]
            } else {
                fs::write(p.join("note"), b"stage me\n")?;
                ["add", "note"]
            };
            let before = (
                index(p)?,
                git(p, &["rev-parse", "HEAD"])?,
                fs::read(p.join("note"))?,
            );
            let hook = p.join(".git/hooks").join(name);
            write_executable(&hook, b"#!/bin/sh\necho ran >hook-ran\n")?;
            let out = command(p, bin).args(args).output()?;
            if bin == "git" {
                assert!(
                    out.status.success() && p.join("hook-ran").exists(),
                    "{name}: {out:?}"
                );
            } else {
                assert_eq!(out.status.code(), Some(128), "{out:?}");
                assert!(
                    String::from_utf8(out.stderr)?.contains(&format!("unsupported {name} hook"))
                );
                assert!(!p.join("hook-ran").exists() && !p.join(".git/index.lock").exists());
                assert_eq!(
                    before,
                    (
                        index(p)?,
                        git(p, &["rev-parse", "HEAD"])?,
                        fs::read(p.join("note"))?
                    )
                );
            }
        }
    }
    Ok(())
}

// A one-record pack whose REF_DELTA refers to the very OID in its
// index. Keep both checksums and the record CRC valid to reach resolution.
fn cycle(p: &Path, width: usize) -> Result {
    let payload = ok(
        pipe(
            p,
            "git",
            &["hash-object", "-w", "--stdin"],
            b"\x01\x01\x01x",
        )?,
        &[],
    )?;
    let full = ok(
        pipe(p, "git", &["pack-objects", "--stdout"], &payload)?,
        &[],
    )?;
    assert_eq!(full[12], 0x34);
    let mut pack = full[..12].to_vec();
    pack.push(0x74);
    pack.extend(vec![0x42; width]);
    pack.extend_from_slice(&full[13..full.len() - width]);
    let mut crc = u32::MAX;
    for b in &pack[12..] {
        crc ^= u32::from(*b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ if crc & 1 != 0 { 0xedb88320 } else { 0 };
        }
    }
    let hash = digest(&pack, width);
    pack.extend(&hash);
    for bin in BINS {
        let out = pipe(p, bin, &["index-pack", "--stdin"], &pack)?;
        assert!(!out.status.success(), "{bin}: {out:?}");
    }
    let mut idx = b"\xfftOc\0\0\0\x02".to_vec();
    for i in 0..256 {
        idx.extend(u32::from(i >= 0x42).to_be_bytes());
    }
    idx.extend(vec![0x42; width]);
    idx.extend((!crc).to_be_bytes());
    idx.extend(12u32.to_be_bytes());
    idx.extend(&hash);
    idx.extend(digest(&idx, width));
    let hex = hash.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let base = p.join(".git/objects/pack").join(format!("pack-{hex}"));
    fs::write(base.with_extension("pack"), pack)?;
    fs::write(base.with_extension("idx"), idx)?;
    let result = command(p, RGIT)
        .args(["cat-file", "-p", &"42".repeat(width)])
        .output()?;
    assert!(
        !result.status.success() && String::from_utf8_lossy(&result.stderr).contains("delta cycle"),
        "{result:?}"
    );
    Ok(())
}

// upstream=t5314
// upstream=t5315
// upstream=t0081
#[test]
fn pack_levels_repack_lookup_and_cycles() -> Result {
    for (hash, width) in [("sha1", 20), ("sha256", 32)] {
        let temp = repo(hash)?;
        let p = temp.path();
        let data = b"frequently repeated input\n".repeat(2048);
        let oid = ok(
            pipe(p, "git", &["hash-object", "-w", "--stdin"], &data)?,
            &[],
        )?;
        for bin in BINS {
            for level in -2..=10 {
                let args = [
                    "pack-objects",
                    "--stdout",
                    &format!("--compression={level}"),
                ];
                let out = pipe(p, bin, &args, &oid)?;
                if !(-1..=9).contains(&level) {
                    assert_eq!(out.status.code(), Some(128), "{args:?} {out:?}");
                    assert!(out.stdout.is_empty());
                    continue;
                }
                let pack = ok(out, &args)?;
                assert_eq!(pack.len() > data.len(), level == 0, "{bin} {level}");
                // Skip the variable-length pack header. RFC 1950 encodes
                // the compression class in the high two bits of FLG.
                let mut pos = 12;
                while pack[pos] & 0x80 != 0 {
                    pos += 1;
                }
                let class = match level {
                    0 | 1 => 0,
                    2..=5 => 1,
                    -1 | 6 => 2,
                    _ => 3,
                };
                assert_eq!(pack[pos + 2] >> 6, class, "{bin} {level}");
                let path = p.join("inspect.pack");
                fs::write(&path, pack)?;
                git(p, &["index-pack", "inspect.pack"])?;
                fs::remove_file(p.join("inspect.idx"))?;
                fs::remove_file(path)?;
            }
            let configured = pipe(
                p,
                bin,
                &[
                    "-c",
                    "core.compression=9",
                    "-c",
                    "pack.compression=0",
                    "pack-objects",
                    "--stdout",
                ],
                &oid,
            )?;
            assert!(ok(configured, &[])?.len() > data.len());
            run(p, bin, &["repack", "-ad"])?;
            assert_eq!(run(p, bin, &["cat-file", "blob", "HEAD:note"])?, b"first\n");
            git(p, &["fsck", "--strict"])?;
        }
        cycle(p, width)?;
    }
    Ok(())
}

// upstream=t0018
// upstream=t0029
// upstream=t0213
#[test]
fn advice_unsetenvvars_and_trace_ancestry() -> Result {
    let temp = repo("sha1")?;
    let p = temp.path();
    for args in [
        &["add"][..],
        &["--no-advice", "add"],
        &["-c", "advice.addEmptyPathspec=true", "add"],
        &["-c", "advice.addEmptyPathspec=false", "add"],
        &[
            "-c",
            "core.unsetenvvars=ONE,TWO",
            "config",
            "--get",
            "core.unsetenvvars",
        ],
    ] {
        let expected = command(p, "git").args(args).output()?;
        let actual = command(p, RGIT).args(args).output()?;
        assert!(
            expected.status.success() && actual.status.success(),
            "{args:?} {expected:?} {actual:?}"
        );
        assert_eq!(actual.stdout, expected.stdout, "{args:?}");
        assert_eq!(actual.stderr, expected.stderr, "{args:?}");
    }
    // Use the built CLI itself as a native environment probe. The child
    // reports the pager setting without executing a pager or a shell.
    let probe = p.join(format!("git-pager-probe{}", std::env::consts::EXE_SUFFIX));
    if fs::hard_link(RGIT, &probe).is_err() {
        fs::copy(RGIT, &probe)?;
    }
    for bin in BINS {
        let output = command(p, bin)
            .env("GIT_EXEC_PATH", p)
            .env("PAGER", "fallback-pager")
            .env("GIT_PAGER", "probe-pager")
            .args([
                "-c",
                "core.unsetenvvars=GIT_PAGER",
                "pager-probe",
                "var",
                "GIT_PAGER",
            ])
            .output()?;
        let actual = String::from_utf8(ok(output, &["pager-probe"])?)?;
        // External subcommands inherit GIT_PAGER even on Git for Windows.
        assert_eq!(actual.trim(), "probe-pager", "{bin}");

        let output = command(p, bin)
            .env("GIT_TRACE2_EVENT", "1")
            .args(["status", "--porcelain"])
            .output()?;
        assert!(output.status.success());
        let trace = String::from_utf8(output.stderr)?;
        let start = trace.find(r#""event":"start""#).ok_or("missing start")?;
        let parents = trace
            .find(r#""event":"cmd_ancestry""#)
            .ok_or("missing ancestry")?;
        let name = trace
            .find(r#""event":"cmd_name""#)
            .ok_or("missing command name")?;
        assert!(
            start < parents && parents < name && trace[parents..name].contains(r#""ancestry":["#),
            "{trace}"
        );
        #[cfg(target_os = "linux")]
        assert!(trace[parents..name].contains("cli_suite"), "{trace}");
    }
    Ok(())
}
