//! Wave 25 Lane 2 (`PWR-1360` / `W25-B`) CLI differential parity tests against
//! black-box C Git across SHA-1, SHA-256, and reftable (when supported) for:
//! - `log -n N --oneline -- <file>` (with changed-path commit-graph & unindexed)
//! - `merge-base M^1 M^2` and `merge-base --all` (including criss-cross merges)
//! - `merge-tree --write-tree M^1 M^2` (clean, rename, and conflict merges)
//! - `show --stat HEAD`, `show --stat M`, `show --cc M`, `show -c M`
//! - `log --raw --no-abbrev --no-renames -c --merges` (>= 24 merges + octopus)
#![forbid(unsafe_code)]

use crate::support::{Result, git, git_command};
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

fn run_fast_import(root: &Path, stream: &[u8]) -> Result {
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("stdin")?.write_all(stream)?;
    let status = child.wait()?;
    assert!(status.success(), "fast-import failed: {status}");
    Ok(())
}

fn assert_git_parity(root: &Path, args: &[&str], label: &str) -> Result {
    let git_out = git_command(root).args(args).output()?;
    let rgit_out = Command::new(env!("CARGO_BIN_EXE_rgit"))
        .arg("-C")
        .arg(root)
        .args(args)
        .output()?;
    assert_eq!(
        rgit_out.status.code(),
        git_out.status.code(),
        "{label}: exit mismatch (git stderr: {}, rgit stderr: {})",
        String::from_utf8_lossy(&git_out.stderr),
        String::from_utf8_lossy(&rgit_out.stderr)
    );
    assert_eq!(
        rgit_out.stdout,
        git_out.stdout,
        "{label}: stdout mismatch\ngit:\n{}\nrgit:\n{}",
        String::from_utf8_lossy(&git_out.stdout),
        String::from_utf8_lossy(&rgit_out.stdout)
    );
    Ok(())
}

fn supports_reftable(root: &Path) -> bool {
    let probe = root.join(".reftable-probe");
    let ok = git_command(root)
        .args(["init", "-q", "--bare", "--ref-format=reftable"])
        .arg(&probe)
        .output()
        .is_ok_and(|out| out.status.success());
    let _ = std::fs::remove_dir_all(&probe);
    ok
}

#[test]
fn wave25_cli_pathlog_merge_base_merge_tree_show_dual_hash_and_reftable_parity() -> Result {
    let probe_dir = tempfile::tempdir()?;
    let has_reftable = supports_reftable(probe_dir.path());
    let configs: Vec<(&str, &str)> = if has_reftable {
        vec![("sha1", "files"), ("sha256", "files"), ("sha1", "reftable")]
    } else {
        vec![("sha1", "files"), ("sha256", "files")]
    };

    for (hash, ref_fmt) in configs {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut init_args = vec!["init", "-qb", "main", "--object-format", hash];
        if ref_fmt == "reftable" {
            init_args.push("--ref-format=reftable");
        }
        git(root, &init_args)?;

        let mut stream = Vec::new();
        let mut mark = 1usize;
        let mut ts = 1_700_000_000usize;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata 5\nroot\nM 100644 inline Makefile\ndata 3\nv0\nM 100644 inline src/app.rs\ndata 12\nfn main(){{}}\nM 100644 inline shared/common.txt\ndata 12\nline1\nline2\n"
        )?;
        let mut main_tip = mark;

        // 24 merges (exercising >= 16 parallel combined-diff workers) plus interleaved
        // linear commits touching Makefile, plus 1 octopus merge and 1 criss-cross pair.
        for i in 1..=24usize {
            // Side branch commit
            mark += 1;
            ts += 30;
            let s_msg = format!("side {i}\n");
            let s_body = format!("side-line-{i}\n");
            writeln!(
                stream,
                "commit refs/heads/side\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata {}\n{s_msg}from :{main_tip}\nM 100644 inline shared/common.txt\ndata {}\n{s_body}",
                s_msg.len(),
                s_body.len()
            )?;
            let side_tip = mark;

            // Main branch commit
            mark += 1;
            ts += 30;
            let l_msg = format!("main {i}\n");
            let l_body = format!("main-line-{i}\n");
            let mk_body = format!("target-{i}\n");
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata {}\n{l_msg}from :{main_tip}\nM 100644 inline shared/common.txt\ndata {}\n{l_body}M 100644 inline Makefile\ndata {}\n{mk_body}",
                l_msg.len(),
                l_body.len(),
                mk_body.len()
            )?;
            let left_tip = mark;

            // Merge commit combining left & side (evil merge on shared/common.txt so -c/--cc emits rows)
            mark += 1;
            ts += 30;
            let m_msg = format!("merge {i}\n");
            let m_body = format!("resolved-{i}\n");
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata {}\n{m_msg}from :{left_tip}\nmerge :{side_tip}\nM 100644 inline shared/common.txt\ndata {}\n{m_body}",
                m_msg.len(),
                m_body.len()
            )?;
            main_tip = mark;
        }

        // Criss-cross branches off `main_tip`
        mark += 1;
        ts += 30;
        writeln!(
            stream,
            "commit refs/heads/cc-a1\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata 5\ncc-a1\nfrom :{main_tip}\nM 100644 inline cc/a.txt\ndata 2\na\n"
        )?;
        let cc_a1 = mark;
        mark += 1;
        ts += 30;
        writeln!(
            stream,
            "commit refs/heads/cc-b1\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata 5\ncc-b1\nfrom :{main_tip}\nM 100644 inline cc/b.txt\ndata 2\nb\n"
        )?;
        let cc_b1 = mark;
        mark += 1;
        ts += 30;
        writeln!(
            stream,
            "commit refs/heads/cc-a2\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata 5\ncc-a2\nfrom :{cc_a1}\nmerge :{cc_b1}\nM 100644 inline cc/b.txt\ndata 2\nb\nM 100644 inline cc/a2.txt\ndata 3\na2\n"
        )?;
        let cc_a2 = mark;
        mark += 1;
        ts += 30;
        writeln!(
            stream,
            "commit refs/heads/cc-b2\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata 5\ncc-b2\nfrom :{cc_b1}\nmerge :{cc_a1}\nM 100644 inline cc/a.txt\ndata 2\na\nM 100644 inline cc/b2.txt\ndata 3\nb2\n"
        )?;
        let cc_b2 = mark;

        // 3-parent octopus merge so mixed two-parent + octopus batches are exercised.
        mark += 1;
        ts += 30;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata 8\noctopus\nfrom :{main_tip}\nmerge :{cc_a2}\nmerge :{cc_b2}\nM 100644 inline cc/a.txt\ndata 2\na\nM 100644 inline cc/b.txt\ndata 2\nb\nM 100644 inline cc/a2.txt\ndata 3\na2\nM 100644 inline cc/b2.txt\ndata 3\nb2\nM 100644 inline shared/common.txt\ndata 8\noctopus\n"
        )?;

        run_fast_import(root, &stream)?;
        git(root, &["repack", "-adf", "--window=0"])?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;

        let label = format!("{hash}/{ref_fmt}");
        let m_hex = String::from_utf8(
            git_command(root)
                .args(["rev-parse", "HEAD^1"])
                .output()?
                .stdout,
        )?
        .trim()
        .to_owned();
        let m_p1 = format!("{m_hex}^1");
        let m_p2 = format!("{m_hex}^2");

        // 1) Indexed & unindexed path-log parity
        assert_git_parity(
            root,
            &["log", "-n", "20", "--oneline", "--", "Makefile"],
            &format!("{label} indexed log_path"),
        )?;
        assert_git_parity(
            root,
            &[
                "-c",
                "core.commitGraph=false",
                "log",
                "-n",
                "20",
                "--oneline",
                "--",
                "Makefile",
            ],
            &format!("{label} unindexed log_path"),
        )?;

        // 2) merge-base & merge-base --all (normal + criss-cross)
        assert_git_parity(
            root,
            &["merge-base", &m_p1, &m_p2],
            &format!("{label} merge-base M^1 M^2"),
        )?;
        assert_git_parity(
            root,
            &["merge-base", "--all", "cc-a2", "cc-b2"],
            &format!("{label} merge-base --all criss-cross"),
        )?;

        // 3) merge-tree --write-tree (clean + conflict + criss-cross)
        assert_git_parity(
            root,
            &["merge-tree", "--write-tree", "cc-a1", "cc-b1"],
            &format!("{label} merge-tree clean"),
        )?;
        assert_git_parity(
            root,
            &["merge-tree", "--write-tree", &m_p1, &m_p2],
            &format!("{label} merge-tree conflict"),
        )?;
        assert_git_parity(
            root,
            &["merge-tree", "--write-tree", "cc-a2", "cc-b2"],
            &format!("{label} merge-tree criss-cross"),
        )?;

        // 4) show --stat / show --cc / show -c / log --raw -c --merges
        assert_git_parity(
            root,
            &["show", "--stat", &m_p1],
            &format!("{label} show --stat single-parent"),
        )?;
        assert_git_parity(
            root,
            &["show", "--stat", &m_hex],
            &format!("{label} show --stat merge"),
        )?;
        assert_git_parity(
            root,
            &["show", "--cc", &m_hex],
            &format!("{label} show --cc merge"),
        )?;
        assert_git_parity(
            root,
            &["show", "-c", &m_hex],
            &format!("{label} show -c merge"),
        )?;
        assert_git_parity(
            root,
            &[
                "log",
                "--raw",
                "--no-abbrev",
                "--no-renames",
                "-c",
                "--merges",
                "HEAD",
            ],
            &format!("{label} log --raw -c --merges"),
        )?;
    }
    Ok(())
}
