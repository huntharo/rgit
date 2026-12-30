//! Wave 15 Lane 4 (`PWR-1163` / `PWR-1168`) CLI end-to-end interop tests for
//! `rgit multi-pack-index write --bitmap` and `rgit pack-objects --revs --filter=blob:none`.

use crate::support::{Result, git, git_command, rgit, run_rgit_or_spawn};
use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

fn build_multi_pack_repo(root: &Path, hash: &str, n_packs: usize) -> Result {
    git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "maintenance.auto", "false"])?;
    for p in 0..n_packs {
        let mut input = String::new();
        for i in 0..10 {
            let n = p * 10 + i;
            input.push_str(&format!(
                "commit refs/heads/main\ncommitter Cli <c@example.invalid> {} +0000\ndata 8\ncli-{n:04}\n",
                1_700_000_000 + n * 5
            ));
            if p > 0 && i == 0 {
                input.push_str("from refs/heads/main^0\n");
            }
            let body = format!("cli body {n:04}\n");
            input.push_str(&format!(
                "M 100644 inline d{}/f{}.txt\ndata {}\n{body}",
                n % 3,
                n % 8,
                body.len()
            ));
        }
        let mut child = git_command(root)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(input.as_bytes())?;
        }
        let out = child.wait_with_output()?;
        assert!(
            out.status.success(),
            "fast-import: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        git(root, &["repack", "-dq"])?;
    }
    Ok(())
}

#[test]
fn w15_cli_midx_write_bitmap_interop_and_idempotency() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        build_multi_pack_repo(root, hash, 4)?;

        // Initial MIDX + bitmap creation via CLI.
        let out = rgit(root, &["multi-pack-index", "write", "--bitmap"])?;
        assert!(
            out.status.success(),
            "{hash}: rgit midx write --bitmap failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        git(root, &["multi-pack-index", "verify"])?;
        git(root, &["rev-list", "--test-bitmap", "HEAD"])?;

        let rgit_count = rgit(
            root,
            &[
                "rev-list",
                "--use-bitmap-index",
                "--count",
                "--objects",
                "--all",
            ],
        )?;
        assert!(rgit_count.status.success());
        let git_count = git(
            root,
            &[
                "rev-list",
                "--use-bitmap-index",
                "--count",
                "--objects",
                "--all",
            ],
        )?;
        assert_eq!(rgit_count.stdout, git_count.stdout, "{hash}");

        // Idempotent re-run preserves valid MIDX + bitmap.
        let out2 = rgit(root, &["multi-pack-index", "write", "--bitmap"])?;
        assert!(
            out2.status.success(),
            "{hash}: idempotent midx write failed: {}",
            String::from_utf8_lossy(&out2.stderr)
        );
        git(root, &["multi-pack-index", "verify"])?;
        git(root, &["rev-list", "--test-bitmap", "HEAD"])?;

        // Explicit --preferred-pack rebuilds and verifies cleanly.
        let pack_dir = root.join(".git/objects/pack");
        let mut idxs: Vec<String> = fs::read_dir(&pack_dir)?
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.ends_with(".idx").then_some(name)
            })
            .collect();
        idxs.sort();
        let preferred = idxs.last().ok_or("missing idx")?;
        let out3 = rgit(
            root,
            &[
                "multi-pack-index",
                "write",
                "--bitmap",
                "--preferred-pack",
                preferred,
            ],
        )?;
        assert!(
            out3.status.success(),
            "{hash}: --preferred-pack failed: {}",
            String::from_utf8_lossy(&out3.stderr)
        );
        git(root, &["multi-pack-index", "verify"])?;
        git(root, &["rev-list", "--test-bitmap", "HEAD"])?;
    }
    Ok(())
}

#[test]
fn w15_cli_pack_objects_revs_filter_blob_none_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        build_multi_pack_repo(root, hash, 1)?;
        git(root, &["repack", "-adq"])?;

        for with_graph in [false, true] {
            if with_graph {
                git(root, &["commit-graph", "write", "--reachable"])?;
            }
            for filtered in [true, false] {
                let mut args = vec!["pack-objects", "--stdout", "--revs", "-q"];
                if filtered {
                    args.push("--filter=blob:none");
                }
                let stdin_data = b"HEAD\n^HEAD~5\n";

                let mut rcmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
                rcmd.arg("-C")
                    .arg(root)
                    .args(&args)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
                    .env_remove("GIT_CONFIG_COUNT")
                    .env_remove("GIT_CONFIG_PARAMETERS");
                let rout = run_rgit_or_spawn(&mut rcmd, stdin_data)?;
                assert!(
                    rout.status.success(),
                    "{hash} graph={with_graph} filtered={filtered}: {}",
                    String::from_utf8_lossy(&rout.stderr)
                );

                let mut gchild = git_command(root)
                    .args(&args)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()?;
                if let Some(mut stdin) = gchild.stdin.take() {
                    stdin.write_all(stdin_data)?;
                }
                let gout = gchild.wait_with_output()?;
                assert!(gout.status.success());

                let tmp = tempfile::tempdir()?;
                let rp = tmp.path().join("rgit.pack");
                let ri = tmp.path().join("rgit.idx");
                let gp = tmp.path().join("git.pack");
                let gi = tmp.path().join("git.idx");
                fs::write(&rp, &rout.stdout)?;
                fs::write(&gp, &gout.stdout)?;

                let mut idx_args = vec!["index-pack"];
                if !filtered {
                    idx_args.push("--strict");
                }
                idx_args.extend(["-o", ri.to_str().ok_or("ri")?, rp.to_str().ok_or("rp")?]);
                git(root, &idx_args)?;
                git(
                    root,
                    &[
                        "index-pack",
                        "-o",
                        gi.to_str().ok_or("gi")?,
                        gp.to_str().ok_or("gp")?,
                    ],
                )?;

                let parse = |p: &Path| -> Result<BTreeSet<String>> {
                    let v = git(root, &["verify-pack", "-v", p.to_str().ok_or("p")?])?;
                    Ok(String::from_utf8(v.stdout)?
                        .lines()
                        .filter_map(|l| l.split_whitespace().next())
                        .filter(|id| id.len() >= 40 && id.bytes().all(|b| b.is_ascii_hexdigit()))
                        .map(str::to_owned)
                        .collect())
                };
                assert_eq!(
                    parse(&ri)?,
                    parse(&gi)?,
                    "{hash} graph={with_graph} filtered={filtered}"
                );
            }
        }
    }
    Ok(())
}
