//! Wave 22 Lane 1 CLI parity regression tests across SHA-1 and SHA-256 for
//! `log --ignore-missing --format=%H`, `log -S <needle> -- <path>`, batched
//! `log --raw --no-abbrev --no-renames -c --merges` with interspersed octopus
//! merges, `describe --tags`, `rev-list --topo-order`, `rev-list --first-parent`,
//! `merge-base`, and `merge-tree --write-tree`.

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
fn wave22_cli_log_ignore_missing_format_and_pickaxe_dual_hash_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;

        let mut stream = Vec::new();
        for i in 1..=60usize {
            let msg = format!("commit {i}\n");
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{i}\ncommitter A <a@b.test> {} +0000\ndata {}\n{msg}",
                1_700_000_000 + i * 10,
                msg.len()
            )?;
            if i % 7 == 0 {
                let body = format!("alpha\nneedle_token_{}\nomega\n", i % 2);
                writeln!(
                    stream,
                    "M 100644 inline init/main.c\ndata {}\n{body}",
                    body.len()
                )?;
            } else {
                let body = format!("other {i}\n");
                writeln!(
                    stream,
                    "M 100644 inline other/file.c\ndata {}\n{body}",
                    body.len()
                )?;
            }
            if i % 15 == 0 {
                writeln!(stream, "reset refs/tags/v{i}\nfrom :{i}")?;
            }
        }
        run_fast_import(root, &stream)?;
        git(root, &["repack", "-adf", "--window=0"])?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;

        // Fast-parse + `%H` rev-list fast path with `--ignore-missing`
        assert_git_parity(
            root,
            &[
                "log",
                "--ignore-missing",
                "--format=%H",
                "-n",
                "25",
                "refs/heads/absent-w22..HEAD",
                "HEAD",
            ],
            &format!("{hash} ignore-missing %H"),
        )?;

        // Verify format probes do NOT misfire on non-`%H\n` templates
        assert_git_parity(
            root,
            &["log", "--format=format:%H", "-n", "10", "HEAD"],
            &format!("{hash} format:%H (no trailing newline)"),
        )?;
        assert_git_parity(
            root,
            &["log", "--format=%H%d", "-n", "10", "HEAD"],
            &format!("{hash} %H%d decorations"),
        )?;
        assert_git_parity(
            root,
            &["log", "--format=%h", "-n", "10", "HEAD"],
            &format!("{hash} %h abbreviated"),
        )?;

        // Fast-parse `-S <needle>` and `-S<needle>` pickaxe with path filter
        assert_git_parity(
            root,
            &[
                "log",
                "-S",
                "needle_token_1",
                "-n",
                "5",
                "--oneline",
                "--",
                "init/main.c",
            ],
            &format!("{hash} pickaxe -S separated"),
        )?;
        assert_git_parity(
            root,
            &[
                "log",
                "-Sneedle_token_1",
                "-n",
                "5",
                "--oneline",
                "--",
                "init/main.c",
            ],
            &format!("{hash} pickaxe -S attached"),
        )?;
        assert_git_parity(
            root,
            &["log", "-n", "10", "--oneline", "--", "init/main.c"],
            &format!("{hash} path-log oneline"),
        )?;
    }
    Ok(())
}

#[test]
fn wave22_cli_combined_raw_interspersed_octopus_and_dag_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;

        let mut stream = Vec::new();
        writeln!(
            stream,
            "commit refs/heads/main\nmark :1\ncommitter A <a@b.test> 1700000000 +0000\ndata 5\ninit\nM 100644 inline shared.txt\ndata 5\nbase\n"
        )?;
        let mut next = 2usize;
        let mut tip = 1usize;
        let mut ts = 1_700_000_010usize;
        for step in 0..24usize {
            let s1 = next;
            next += 1;
            ts += 10;
            let b1 = format!("s1-{step}\n");
            writeln!(
                stream,
                "commit refs/heads/s1\nmark :{s1}\ncommitter A <a@b.test> {ts} +0000\ndata 3\ns1\nfrom :{tip}\nM 100644 inline shared.txt\ndata {}\n{b1}",
                b1.len()
            )?;
            let mp = next;
            next += 1;
            ts += 10;
            let bm = format!("mp-{step}\n");
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{mp}\ncommitter A <a@b.test> {ts} +0000\ndata 3\nmp\nfrom :{tip}\nM 100644 inline shared.txt\ndata {}\n{bm}",
                bm.len()
            )?;
            let octo = if step == 7 || step == 16 {
                let s2 = next;
                next += 1;
                ts += 10;
                let b2 = format!("s2-{step}\n");
                writeln!(
                    stream,
                    "commit refs/heads/s2\nmark :{s2}\ncommitter A <a@b.test> {ts} +0000\ndata 3\ns2\nfrom :{tip}\nM 100644 inline shared.txt\ndata {}\n{b2}",
                    b2.len()
                )?;
                Some(s2)
            } else {
                None
            };
            let m = next;
            next += 1;
            ts += 10;
            let br = format!("res-{step}\n");
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{m}\ncommitter A <a@b.test> {ts} +0000\ndata 4\nmrg\nfrom :{mp}\nmerge :{s1}"
            )?;
            if let Some(s2) = octo {
                writeln!(stream, "merge :{s2}")?;
            }
            writeln!(
                stream,
                "M 100644 inline shared.txt\ndata {}\n{br}",
                br.len()
            )?;
            if step == 3 {
                writeln!(stream, "reset refs/tags/v0.1\nfrom :{m}")?;
            }
            tip = m;
        }
        run_fast_import(root, &stream)?;
        git(root, &["pack-refs", "--all"])?;
        git(root, &["repack", "-adf", "--window=0"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;

        assert_git_parity(
            root,
            &[
                "log",
                "--raw",
                "--no-abbrev",
                "--no-renames",
                "-c",
                "--merges",
                "v0.1..HEAD",
            ],
            &format!("{hash} combined raw with interspersed octopuses"),
        )?;
        assert_git_parity(
            root,
            &["rev-list", "--topo-order", "-n", "20", "HEAD"],
            &format!("{hash} rev-list topo-order"),
        )?;
        assert_git_parity(
            root,
            &["rev-list", "--first-parent", "HEAD~15..HEAD"],
            &format!("{hash} rev-list first-parent"),
        )?;
        assert_git_parity(
            root,
            &["rev-list", "--left-right", "--count", "HEAD^1...HEAD^2"],
            &format!("{hash} rev-list left-right count"),
        )?;
        assert_git_parity(
            root,
            &["merge-base", "--all", "HEAD^1", "HEAD^2"],
            &format!("{hash} merge-base --all"),
        )?;
        assert_git_parity(
            root,
            &[
                "merge-base",
                "--independent",
                "HEAD",
                "HEAD^1",
                "HEAD^2",
                "v0.1",
            ],
            &format!("{hash} merge-base --independent"),
        )?;
        assert_git_parity(
            root,
            &["describe", "--tags", "--always", "HEAD"],
            &format!("{hash} describe --tags"),
        )?;
        assert_git_parity(
            root,
            &["merge-tree", "--write-tree", "HEAD^1", "HEAD^2"],
            &format!("{hash} merge-tree --write-tree"),
        )?;
    }
    Ok(())
}

#[test]
fn wave22_cli_log_format_with_source_mark_notes_and_trailers_dual_hash_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        git(root, &["config", "user.name", "Tester"])?;
        git(root, &["config", "user.email", "t@example.invalid"])?;

        std::fs::write(root.join("f.txt"), "base\n")?;
        git(root, &["add", "f.txt"])?;
        git(
            root,
            &[
                "commit",
                "-qm",
                "base\n\nSigned-off-by: Base <b@example.invalid>",
            ],
        )?;

        git(root, &["checkout", "-qb", "side"])?;
        std::fs::write(root.join("f.txt"), "side\n")?;
        git(
            root,
            &[
                "commit",
                "-qam",
                "side change\n\nReviewed-by: Side <s@example.invalid>",
            ],
        )?;

        git(root, &["checkout", "-q", "main"])?;
        std::fs::write(root.join("f.txt"), "main\n")?;
        git(
            root,
            &[
                "commit",
                "-qam",
                "main change\n\nSigned-off-by: Main <m@example.invalid>",
            ],
        )?;
        git(root, &["notes", "add", "-m", "note on main", "HEAD"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;

        assert_git_parity(
            root,
            &["log", "--format=%H%S", "main", "side"],
            &format!("{hash} log --format=%H%S"),
        )?;
        assert_git_parity(
            root,
            &["log", "--left-right", "--format=%H%m", "main...side"],
            &format!("{hash} log --left-right --format=%H%m"),
        )?;
        assert_git_parity(
            root,
            &[
                "log",
                "--left-right",
                "--cherry-mark",
                "--format=%H%m",
                "main...side",
            ],
            &format!("{hash} log --left-right --cherry-mark --format=%H%m"),
        )?;
        assert_git_parity(
            root,
            &["log", "--notes", "--format=%H%N", "main"],
            &format!("{hash} log --notes --format=%H%N"),
        )?;
        assert_git_parity(
            root,
            &["log", "--format=%H%(trailers:only,unfold)", "main"],
            &format!("{hash} log --format=%H%(trailers:only,unfold)"),
        )?;
    }
    Ok(())
}
