//! Wave 23 Lane 1 end-to-end CLI parity tests across SHA-1 and SHA-256:
//! - PWR-1309 (W23-A): `rev-list --bisect` and `--bisect-all` with pathspecs
//! - PWR-1310 (W23-B): `merge-base --octopus` (`<hex>^1..^5`, `--all`, disjoint)
//! - PWR-1313 (W23-E/G): `describe --contains` and `describe --debug`
//! - PWR-1317 (W23-L): graph-only `log --format` (`%h`, `%H`, `%p`, `%P`, `%t`,
//!   `%T`, `%ct`, `%m`, `format:`, `tformat:`) + `rev-list --author-date-order --boundary`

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

#[test]
fn wave23_cli_bisect_octopus_describe_and_graph_log_dual_hash_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;

        let mut stream = Vec::new();
        let mut ts = 1_700_000_000usize;
        let mut next_ts = || {
            ts += 60;
            ts
        };
        // 1..=20 base commits touching mm/ and other/
        for i in 1..=20usize {
            let msg = format!("base {i}\n");
            let author_ts = 1_650_000_000 + ((i * 11) % 20) * 60;
            let commit_ts = next_ts();
            if i % 4 == 1 {
                let body = format!("mm-{i}\n");
                writeln!(
                    stream,
                    "commit refs/heads/base\nmark :{i}\nauthor A <a@b.test> {author_ts} +0000\ncommitter C <c@b.test> {commit_ts} +0000\ndata {}\n{msg}M 100644 inline mm/mem.c\ndata {}\n{body}",
                    msg.len(),
                    body.len()
                )?;
            } else {
                let body = format!("other-{i}\n");
                writeln!(
                    stream,
                    "commit refs/heads/base\nmark :{i}\nauthor A <a@b.test> {author_ts} +0000\ncommitter C <c@b.test> {commit_ts} +0000\ndata {}\n{msg}M 100644 inline other/f.c\ndata {}\n{body}",
                    msg.len(),
                    body.len()
                )?;
            }
        }
        writeln!(
            stream,
            "tag v1.0\nfrom :5\ntagger A <a@b.test> {} +0000\ndata 4\nv1.0",
            next_ts()
        )?;
        writeln!(stream, "reset refs/tags/v1.0-lw\nfrom :10")?;

        // 5 side branches for 5-parent octopus merge
        let mut mark = 20usize;
        let mut octo_parents = Vec::new();
        for (b, fork) in [8usize, 10, 12, 14, 16].into_iter().enumerate() {
            let mut prev = fork;
            for step in 1..=4usize {
                mark += 1;
                let msg = format!("b{b}-{step}\n");
                let body = format!("b{b}-{step}\n");
                let path = if b % 2 == 0 && step == 2 {
                    "mm/mem.c"
                } else {
                    "drivers/d.c"
                };
                writeln!(
                    stream,
                    "commit refs/heads/b{b}\nmark :{mark}\ncommitter C <c@b.test> {} +0000\ndata {}\n{msg}from :{prev}\nM 100644 inline {path}\ndata {}\n{body}",
                    next_ts(),
                    msg.len(),
                    body.len()
                )?;
                prev = mark;
            }
            octo_parents.push(prev);
        }
        // 5-parent octopus merge on main
        mark += 1;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{mark}\ncommitter C <c@b.test> {} +0000\ndata 8\noctopus\nfrom :{}\nmerge :{}\nmerge :{}\nmerge :{}\nmerge :{}\nM 100644 inline mm/mem.c\ndata 8\nmerged\n\n",
            next_ts(),
            octo_parents[0],
            octo_parents[1],
            octo_parents[2],
            octo_parents[3],
            octo_parents[4]
        )?;
        let octo_mark = mark;
        writeln!(
            stream,
            "tag v2.0\nfrom :{octo_mark}\ntagger A <a@b.test> {} +0000\ndata 4\nv2.0",
            next_ts()
        )?;
        // Additional commits above v2.0
        for k in 1..=6usize {
            mark += 1;
            let msg = format!("post {k}\n");
            let body = format!("p{k}\n");
            let path = if k % 2 == 0 { "mm/mem.c" } else { "other/f.c" };
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{mark}\ncommitter C <c@b.test> {} +0000\ndata {}\n{msg}M 100644 inline {path}\ndata {}\n{body}",
                next_ts(),
                msg.len(),
                body.len()
            )?;
        }
        writeln!(
            stream,
            "tag v2.1\nfrom :{mark}\ntagger A <a@b.test> {} +0000\ndata 4\nv2.1",
            next_ts()
        )?;

        run_fast_import(root, &stream)?;
        git(root, &["pack-refs", "--all"])?;
        git(root, &["repack", "-adf", "--window=0"])?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;

        // W23-A: rev-list --bisect and --bisect-all with pathspec
        assert_git_parity(
            root,
            &["rev-list", "--bisect", "v1.0..v2.1", "--", "mm/"],
            &format!("{hash} bisect path"),
        )?;
        assert_git_parity(
            root,
            &["rev-list", "--bisect-all", "v1.0..v2.1", "--", "mm/"],
            &format!("{hash} bisect-all path"),
        )?;
        assert_git_parity(
            root,
            &[
                "rev-list",
                "--bisect",
                "--first-parent",
                "v1.0..v2.1",
                "--",
                "mm/",
            ],
            &format!("{hash} bisect first-parent path"),
        )?;

        // W23-B: merge-base --octopus with hex^1..^5 and branch names
        let octo_out = git_command(root)
            .args(["rev-parse", "v2.0^{commit}"])
            .output()?;
        let octo_hex = String::from_utf8(octo_out.stdout)?.trim().to_owned();
        let p_specs: Vec<String> = (1..=5).map(|i| format!("{octo_hex}^{i}")).collect();
        let mut octo_args = vec!["merge-base", "--octopus"];
        octo_args.extend(p_specs.iter().map(String::as_str));
        assert_git_parity(root, &octo_args, &format!("{hash} octopus hex^n"))?;
        assert_git_parity(
            root,
            &["merge-base", "--octopus", "b0", "b1", "b2", "b3", "b4"],
            &format!("{hash} octopus branches"),
        )?;

        // W23-E: describe --contains
        assert_git_parity(
            root,
            &["describe", "--contains", "v2.0^3"],
            &format!("{hash} describe contains merge parent"),
        )?;
        assert_git_parity(
            root,
            &["describe", "--contains", "v2.0^3~2"],
            &format!("{hash} describe contains merge ancestor"),
        )?;
        assert_git_parity(
            root,
            &["describe", "--contains", "v1.0-lw"],
            &format!("{hash} describe contains lightweight"),
        )?;
        assert_git_parity(
            root,
            &["describe", "--contains", "--all", "b4~1"],
            &format!("{hash} describe contains --all"),
        )?;

        // W23-G: describe --debug (stdout + stderr trace parity against Git,
        // including multiple candidates and `--candidates=1`)
        for debug_args in [
            vec!["describe", "--debug", "main~2"],
            vec!["describe", "--debug", "--candidates=1", "main~2"],
            vec!["describe", "--tags", "--debug", "main~2"],
            vec!["describe", "--debug", "--match", "v1.*", "main~2"],
            vec!["describe", "--debug", "v2.0"],
            vec!["describe", "--debug", "--first-parent", "main~2"],
            vec!["describe", "--debug", "--contains", "v2.0^2"],
            vec!["describe", "--debug", "--always", "--match", "nope", "main"],
        ] {
            assert_git_parity(root, &debug_args, &format!("{hash} {debug_args:?}"))?;
            let git_out = git_command(root).args(&debug_args).output()?;
            let rgit_out = Command::new(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(root)
                .args(&debug_args)
                .output()?;
            assert!(git_out.status.success() && rgit_out.status.success());
            assert_eq!(
                String::from_utf8_lossy(&rgit_out.stderr),
                String::from_utf8_lossy(&git_out.stderr),
                "{hash} {debug_args:?}: describe --debug stderr trace must match Git"
            );
        }

        // Regression checks for review findings #5 (--disk-usage on ordered
        // graph walks), #11 (--reverse --boundary --author-date-order), and
        // #12 (--no-walk with pathspec simplification).
        for extra_args in [
            vec!["rev-list", "--date-order", "--disk-usage", "main"],
            vec!["rev-list", "--topo-order", "--disk-usage", "main"],
            vec!["rev-list", "--no-walk", "main", "--", "mm/a.c"],
            vec!["rev-list", "--no-walk", "main", "base", "--", "mm/a.c"],
            vec![
                "log",
                "--reverse",
                "--boundary",
                "--author-date-order",
                "--format=%m%H",
                "base..main",
            ],
            vec![
                "log",
                "--reverse",
                "--boundary",
                "--left-right",
                "--format=%m%H",
                "base...main",
            ],
        ] {
            assert_git_parity(root, &extra_args, &format!("{hash} {extra_args:?}"))?;
        }

        // W23-L: graph-only log --format variants + --boundary / --left-right / --reverse / orders
        for log_args in [
            vec!["log", "--boundary", "--format=%m %h %p", "base..main"],
            vec![
                "log",
                "--boundary",
                "--topo-order",
                "--format=%H %P %T %ct %m",
                "base..main",
            ],
            vec![
                "log",
                "--boundary",
                "--date-order",
                "--format=%h %t %p %ct",
                "base..main",
            ],
            vec![
                "log",
                "--boundary",
                "--reverse",
                "--format=format:%m %h %p",
                "base..main",
            ],
            vec![
                "log",
                "--boundary",
                "--left-right",
                "--format=tformat:%m %h %p",
                "base...main",
            ],
            vec![
                "log",
                "--boundary",
                "--author-date-order",
                "--format=%m %H %P %ct",
                "base..main",
            ],
            vec![
                "rev-list",
                "--author-date-order",
                "--boundary",
                "base..main",
            ],
        ] {
            assert_git_parity(root, &log_args, &format!("{hash} {log_args:?}"))?;
        }
    }
    Ok(())
}
