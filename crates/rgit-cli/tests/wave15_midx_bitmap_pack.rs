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

#[test]
fn sparse_range_respects_exclusions_and_graph_policy() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        for (i, date) in ["1700000200 +0000", "1700000000 +0000"].iter().enumerate() {
            fs::write(root.join("f"), i.to_string())?;
            git(root, &["add", "f"])?;
            let commit = git_command(root)
                .args(["commit", "-qm", "update"])
                .env("GIT_COMMITTER_DATE", date)
                .output()?;
            assert!(commit.status.success(), "{commit:?}");
        }
        let count = |input: &[u8]| -> Result<u32> {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
            cmd.arg("-C")
                .arg(root)
                .args(["pack-objects", "--stdout", "--revs"]);
            let out = run_rgit_or_spawn(&mut cmd, input)?;
            assert!(out.status.success(), "{out:?}");
            Ok(u32::from_be_bytes(out.stdout[8..12].try_into()?))
        };
        assert_eq!(count(b"HEAD~1\n^HEAD\n")?, 0);
        git(root, &["commit-graph", "write", "--reachable"])?;
        let graph = root.join(".git/objects/info/commit-graph");
        let mut raw = fs::read(&graph)?;
        let tree = |rev: &str| -> Result<Vec<u8>> {
            let id = String::from_utf8(git(root, &["rev-parse", rev])?.stdout)?;
            Ok((0..id.trim().len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&id[i..i + 2], 16))
                .collect::<std::result::Result<_, _>>()?)
        };
        let tip = tree("HEAD^{tree}")?;
        let pos = raw
            .windows(tip.len())
            .position(|v| v == tip)
            .ok_or("tree not found")?;
        raw[pos..pos + tip.len()].copy_from_slice(&tree("HEAD~1^{tree}")?);
        fs::remove_file(&graph)?;
        fs::write(&graph, raw)?;
        assert_eq!(count(b"HEAD\n^HEAD~1\n")?, 3);
        git(root, &["config", "core.commitGraph", "false"])?;
        fs::write(graph, b"invalid")?;
        assert_eq!(count(b"HEAD\n^HEAD~1\n")?, 3);
    }
    Ok(())
}

#[test]
fn w15_cli_over_96_promisor_packs_parity_with_and_without_midx() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        build_multi_pack_repo(root, hash, 2)?;
        git(root, &["checkout", "-q", "main"])?;

        // Generate 100 distinct blobs and pack each into its own promisor pack,
        // giving 102 packs total (> 96) with zero loose objects.
        let scratch = dir.path().join("blobs");
        fs::create_dir_all(&scratch)?;
        let mut path_list = String::new();
        for i in 0..100usize {
            let p = scratch.join(format!("b{i:03}.txt"));
            fs::write(&p, format!("promisor-cli-blob-{hash}-{i:03}\n"))?;
            path_list.push_str(&p.to_string_lossy());
            path_list.push('\n');
        }
        let mut hash_child = git_command(root)
            .args(["hash-object", "-w", "--stdin-paths"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = hash_child.stdin.take() {
            stdin.write_all(path_list.as_bytes())?;
        }
        let hash_out = hash_child.wait_with_output()?;
        assert!(hash_out.status.success(), "{hash_out:?}");
        let oids: Vec<String> = String::from_utf8(hash_out.stdout)?
            .lines()
            .map(ToOwned::to_owned)
            .collect();
        assert_eq!(oids.len(), 100);

        let pack_dir = root.join(".git/objects/pack");
        let pack_prefix = pack_dir.join("pack");
        for oid in &oids {
            let mut p_child = git_command(root)
                .args(["pack-objects", "-q"])
                .arg(&pack_prefix)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            if let Some(mut stdin) = p_child.stdin.take() {
                stdin.write_all(format!("{oid}\n").as_bytes())?;
            }
            let p_out = p_child.wait_with_output()?;
            assert!(p_out.status.success(), "{p_out:?}");
            let pack_hex = String::from_utf8(p_out.stdout)?;
            let pack_hex = pack_hex.trim();
            fs::write(pack_dir.join(format!("pack-{pack_hex}.promisor")), b"")?;
        }
        git(root, &["prune-packed", "-q"])?;

        let idx_count = fs::read_dir(&pack_dir)?
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".idx"))
            .count();
        assert_eq!(idx_count, 102, "{hash}");

        let check_parity = |phase: &str| -> Result {
            for args in [
                &["status", "--porcelain=v1", "-uno"][..],
                &["log", "--oneline", "-n", "20"][..],
                &["blame", "--", "d0/f0.txt"][..],
                &["rev-parse", "--short", "HEAD"][..],
                &["rev-list", "--count", "HEAD"][..],
                &["cat-file", "--batch-all-objects", "--batch-check"][..],
            ] {
                let g = git(root, args)?;
                let r = rgit(root, args)?;
                assert!(
                    r.status.success(),
                    "{hash} ({phase}) rgit {args:?} failed: {}",
                    String::from_utf8_lossy(&r.stderr)
                );
                assert_eq!(
                    r.stdout, g.stdout,
                    "{hash} ({phase}) stdout mismatch on {args:?}"
                );
            }
            // Also spot-check reading the 100th promisor blob directly.
            let g_blob = git(root, &["cat-file", "blob", &oids[99]])?;
            let r_blob = rgit(root, &["cat-file", "blob", &oids[99]])?;
            assert!(r_blob.status.success(), "{hash} ({phase}): {r_blob:?}");
            assert_eq!(r_blob.stdout, g_blob.stdout, "{hash} ({phase})");

            // Check count-objects -v reports exact pack & in-pack counts.
            let g_cnt = String::from_utf8(git(root, &["count-objects", "-v"])?.stdout)?;
            let r_cnt = String::from_utf8(rgit(root, &["count-objects", "-v"])?.stdout)?;
            for key in ["count:", "in-pack:", "packs:"] {
                let g_line = g_cnt.lines().find(|l| l.starts_with(key));
                let r_line = r_cnt.lines().find(|l| l.starts_with(key));
                assert_eq!(r_line, g_line, "{hash} ({phase}) count-objects {key}");
            }
            Ok(())
        };

        // 1. Without MIDX (102 packs > 96).
        check_parity("no-midx-102-packs")?;

        // 2. With MIDX covering all 102 packs.
        git(root, &["multi-pack-index", "write"])?;
        check_parity("with-midx-102-packs")?;

        // 3. Add 1 uncovered pack (103 packs total) on top of the MIDX.
        let extra = scratch.join("extra.txt");
        fs::write(&extra, format!("uncovered-extra-{hash}\n"))?;
        let extra_oid =
            String::from_utf8(git(root, &["hash-object", "-w", &extra.to_string_lossy()])?.stdout)?;
        let extra_oid = extra_oid.trim();
        let mut p_child = git_command(root)
            .args(["pack-objects", "-q"])
            .arg(&pack_prefix)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = p_child.stdin.take() {
            stdin.write_all(format!("{extra_oid}\n").as_bytes())?;
        }
        assert!(p_child.wait_with_output()?.status.success());
        git(root, &["prune-packed", "-q"])?;
        check_parity("with-midx-plus-uncovered-103-packs")?;
        let g_extra = git(root, &["cat-file", "blob", extra_oid])?;
        let r_extra = rgit(root, &["cat-file", "blob", extra_oid])?;
        assert!(r_extra.status.success());
        assert_eq!(r_extra.stdout, g_extra.stdout, "{hash}");
    }
    Ok(())
}
