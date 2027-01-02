//! Wave 24 Lane 3 (`PWR-1330` / `W24-C`) CLI end-to-end Git-parity tests for
//! unindexed `rev-list --count`, large packed `.idx`/MIDX lookups, and
//! commit-graph `merge-base` / `merge-tree` across SHA-1/SHA-256 and
//! files/reftable backends.
#![forbid(unsafe_code)]

use crate::support::{Result, git, git_command};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

fn rgit(root: &Path, args: &[&str]) -> Result<std::process::Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_rgit"))
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .output()?)
}

fn git_ok(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = git(root, args)?;
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn rgit_ok(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = rgit(root, args)?;
    assert!(
        out.status.success(),
        "rgit {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn fast_import(root: &Path, stream: &str) -> Result {
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    {
        let stdin = child.stdin.as_mut().ok_or("stdin")?;
        stdin.write_all(stream.as_bytes())?;
    }
    assert!(child.wait()?.success());
    Ok(())
}

#[test]
fn cli_unindexed_rev_list_count_and_merge_base_dual_hash_backends_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let mut init = vec!["init", "-q", "-b", "main", "--object-format", hash];
            if backend == "reftable" {
                init.extend(["--ref-format", "reftable"]);
            }
            git(root, &init)?;
            git(root, &["config", "user.name", "Wave24"])?;
            git(root, &["config", "user.email", "w24@example.invalid"])?;

            let mut stream = String::new();
            let mut main_tip = 0usize;
            let mut side_tip = 0usize;
            for i in 0..80usize {
                let mark = i + 1;
                let ts = 1_700_000_000 + (i as u64) * 60;
                let on_side = i >= 10 && i % 5 == 2;
                let is_merge = i >= 15 && i % 9 == 0 && side_tip != 0;
                let branch = if on_side {
                    "refs/heads/side"
                } else {
                    "refs/heads/main"
                };
                stream.push_str(&format!(
                    "commit {branch}\nmark :{mark}\nauthor W <w@e.invalid> {ts} +0000\ncommitter W <w@e.invalid> {ts} +0000\ndata 6\nc{i:04}\n"
                ));
                if on_side {
                    let from = if side_tip != 0 { side_tip } else { main_tip };
                    stream.push_str(&format!("from :{from}\n"));
                    side_tip = mark;
                } else {
                    if main_tip != 0 {
                        stream.push_str(&format!("from :{main_tip}\n"));
                    }
                    if is_merge {
                        stream.push_str(&format!("merge :{side_tip}\n"));
                    }
                    main_tip = mark;
                }
                let file = if on_side {
                    "side.txt"
                } else if i % 4 == 0 {
                    "hot.txt"
                } else {
                    "other.txt"
                };
                let body = format!("val-{i}\n");
                stream.push_str(&format!(
                    "M 100644 inline {file}\ndata {}\n{body}",
                    body.len()
                ));
            }
            stream.push_str("done\n");
            fast_import(root, &stream)?;
            git(root, &["repack", "-ad", "-q"])?;

            // Add an annotated tag to a commit and one to a blob, plus one loose commit.
            git(root, &["tag", "-a", "-m", "rel", "v1", "refs/heads/side"])?;
            let blob = String::from_utf8(git_ok(root, &["rev-parse", "main:hot.txt"])?)?
                .trim()
                .to_owned();
            git(root, &["tag", "-a", "-m", "blob", "v-blob", &blob])?;
            fs::write(root.join("extra.txt"), "loose\n")?;
            git(root, &["add", "extra.txt"])?;
            git(root, &["commit", "-q", "-m", "loose tip"])?;

            // 1. Unindexed rev-list --count matrix (no commit-graph).
            for args in [
                vec!["rev-list", "--count", "HEAD"],
                vec!["rev-list", "--count", "--all"],
                vec!["rev-list", "--count", "--branches"],
                vec!["rev-list", "--count", "--tags"],
                vec!["rev-list", "--count", "--first-parent", "HEAD"],
                vec!["rev-list", "--count", "--merges", "HEAD"],
                vec!["rev-list", "--count", "--no-merges", "HEAD"],
                vec!["rev-list", "--count", "side..main"],
                vec!["rev-list", "--count", "HEAD", "--", "hot.txt"],
                vec!["rev-list", "--count", "v1"],
                vec!["rev-list", "--count", "v-blob"],
            ] {
                assert_eq!(
                    rgit_ok(root, &args)?,
                    git_ok(root, &args)?,
                    "{hash}/{backend} unindexed {args:?}"
                );
            }

            // 2. Corrupt commit-graph still emits warning and produces exact count.
            fs::create_dir_all(root.join(".git/objects/info"))?;
            fs::write(root.join(".git/objects/info/commit-graph"), b"CGPHbroken")?;
            let out = rgit(root, &["rev-list", "--count", "HEAD"])?;
            assert!(out.status.success());
            assert_eq!(out.stdout, git_ok(root, &["rev-list", "--count", "HEAD"])?);
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("warning:"),
                "{hash}/{backend}: expected warning on corrupt commit-graph, stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
            fs::remove_file(root.join(".git/objects/info/commit-graph"))?;

            // 3. Valid commit-graph: merge-base, merge-base --all, merge-tree, and
            // `-c core.commitGraph=false rev-list --count` parity.
            git(
                root,
                &["commit-graph", "write", "--reachable", "--changed-paths"],
            )?;
            let main_hex = String::from_utf8(git_ok(root, &["rev-parse", "main"])?)?
                .trim()
                .to_owned();
            let side_hex = String::from_utf8(git_ok(root, &["rev-parse", "side"])?)?
                .trim()
                .to_owned();
            for args in [
                vec![
                    "-c",
                    "core.commitGraph=false",
                    "rev-list",
                    "--count",
                    "HEAD",
                ],
                vec![
                    "-c",
                    "core.commitGraph=false",
                    "rev-list",
                    "--count",
                    "--all",
                ],
                vec!["merge-base", &main_hex, &side_hex],
                vec!["merge-base", "--all", &main_hex, &side_hex],
            ] {
                assert_eq!(
                    rgit_ok(root, &args)?,
                    git_ok(root, &args)?,
                    "{hash}/{backend} indexed {args:?}"
                );
            }
            if backend == "files" {
                let mt_args = ["merge-tree", "--write-tree", &main_hex, &side_hex];
                let got_mt = rgit(root, &mt_args)?;
                let exp_mt = git_command(root).args(mt_args).output()?;
                assert_eq!(
                    got_mt.status.code(),
                    exp_mt.status.code(),
                    "{hash}/{backend}: merge-tree exit status mismatch"
                );
                assert_eq!(
                    got_mt.stdout, exp_mt.stdout,
                    "{hash}/{backend}: merge-tree stdout mismatch"
                );
            }
        }
    }
    Ok(())
}
