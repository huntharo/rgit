//! Wave 24 Lane 1 (`PWR-1328` / `W24-A`) CLI differential parity tests
//! against black-box `git` across SHA-1 & SHA-256, with and without
//! commit-graph, covering unindexed/indexed path-limited `log` and raw
//! combined-diff (`-c`, `--cc`, `--merges`, octopus merges, interspersed
//! non-merges, shallow clones).
#![forbid(unsafe_code)]

use crate::support::{Result, git, git_command};
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

fn rgit_ok(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new(env!("CARGO_BIN_EXE_rgit"))
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .output()?;
    assert!(
        out.status.success(),
        "rgit {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn git_ok(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = git_command(root).args(args).output()?;
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn assert_parity(root: &Path, args: &[&str], label: &str) -> Result {
    let expected = git_ok(root, args)?;
    let actual = rgit_ok(root, args)?;
    assert_eq!(
        String::from_utf8_lossy(&actual),
        String::from_utf8_lossy(&expected),
        "stdout mismatch ({label}) for args {args:?}"
    );
    Ok(())
}

fn fast_import(root: &Path, stream: &str) -> Result {
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("stdin")?
        .write_all(stream.as_bytes())?;
    assert!(child.wait()?.success());
    Ok(())
}

#[test]
fn cli_unindexed_and_indexed_pathlog_dual_hash_matrix_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;

        // Rich DAG exercising root, linear, delete/re-add, file<->dir typechange,
        // TREESAME-to-p1 merge, TREESAME-to-p2 merge, evil merge, and rename.
        let mut s = String::new();
        let mut ts = 1_700_000_000usize;
        let mut next_ts = || {
            ts += 60;
            ts
        };

        // :1 root
        s.push_str(&format!(
            "commit refs/heads/main\nmark :1\nauthor Alice <alice@test> {t} +0000\ncommitter Alice <alice@test> {t} +0000\ndata 13\nroot init dir\nM 100644 inline dir/a.txt\ndata 2\na0\nM 100644 inline dir/sub/c.txt\ndata 2\nc0\nM 100644 inline other/b.txt\ndata 2\nb0\nM 100644 inline swap\ndata 4\nfile\n",
            t = next_ts()
        ));
        // :2 linear change to other/b.txt
        s.push_str(&format!(
            "commit refs/heads/main\nmark :2\nauthor Bob <bob@test> {t} +0000\ncommitter Bob <bob@test> {t} +0000\ndata 11\ntouch other\nfrom :1\nM 100644 inline other/b.txt\ndata 2\nb1\n",
            t = next_ts()
        ));
        // :3 linear change to dir/a.txt
        s.push_str(&format!(
            "commit refs/heads/main\nmark :3\nauthor Alice <alice@test> {t} +0000\ncommitter Alice <alice@test> {t} +0000\ndata 12\nupdate dir a\nfrom :2\nM 100644 inline dir/a.txt\ndata 2\na1\n",
            t = next_ts()
        ));
        // :4 side branch modifying only other/b.txt
        s.push_str(&format!(
            "commit refs/heads/side1\nmark :4\nauthor Bob <bob@test> {t} +0000\ncommitter Bob <bob@test> {t} +0000\ndata 10\nside other\nfrom :2\nM 100644 inline other/b.txt\ndata 2\nb2\n",
            t = next_ts()
        ));
        // :5 merge side1 into main (TREESAME to p1=:3 on dir/)
        s.push_str(&format!(
            "commit refs/heads/main\nmark :5\nauthor Alice <alice@test> {t} +0000\ncommitter Alice <alice@test> {t} +0000\ndata 17\nmerge side1 clean\nfrom :3\nmerge :4\nM 100644 inline other/b.txt\ndata 2\nb2\n",
            t = next_ts()
        ));
        // :6 side2 modifying dir/sub/c.txt
        s.push_str(&format!(
            "commit refs/heads/side2\nmark :6\nauthor Alice <alice@test> {t} +0000\ncommitter Alice <alice@test> {t} +0000\ndata 13\nside2 dir sub\nfrom :5\nM 100644 inline dir/sub/c.txt\ndata 2\nc1\n",
            t = next_ts()
        ));
        // :7 main modifying only other/b.txt
        s.push_str(&format!(
            "commit refs/heads/main\nmark :7\nauthor Bob <bob@test> {t} +0000\ncommitter Bob <bob@test> {t} +0000\ndata 10\nmain other\nfrom :5\nM 100644 inline other/b.txt\ndata 2\nb3\n",
            t = next_ts()
        ));
        // :8 merge side2 into main (TREESAME to p2=:6 on dir/!)
        s.push_str(&format!(
            "commit refs/heads/main\nmark :8\nauthor Bob <bob@test> {t} +0000\ncommitter Bob <bob@test> {t} +0000\ndata 17\nmerge side2 takes\nfrom :7\nmerge :6\nM 100644 inline dir/sub/c.txt\ndata 2\nc1\n",
            t = next_ts()
        ));
        // :9 delete dir/a.txt and typechange swap file -> swap/child.txt
        s.push_str(&format!(
            "commit refs/heads/main\nmark :9\nauthor Alice <alice@test> {t} +0000\ncommitter Alice <alice@test> {t} +0000\ndata 20\ndelete dir a + swap\nfrom :8\nD dir/a.txt\nD swap\nM 100644 inline swap/child.txt\ndata 5\nchild\n",
            t = next_ts()
        ));
        // :10 side3 modifying dir/sub/c.txt for evil merge
        s.push_str(&format!(
            "commit refs/heads/side3\nmark :10\nauthor Bob <bob@test> {t} +0000\ncommitter Bob <bob@test> {t} +0000\ndata 10\nside3 edit\nfrom :9\nM 100644 inline dir/sub/c.txt\ndata 2\nc2\n",
            t = next_ts()
        ));
        // :11 main re-adding dir/a.txt and editing dir/sub/c.txt
        s.push_str(&format!(
            "commit refs/heads/main\nmark :11\nauthor Alice <alice@test> {t} +0000\ncommitter Alice <alice@test> {t} +0000\ndata 14\nreadd dir file\nfrom :9\nM 100644 inline dir/a.txt\ndata 2\na2\nM 100644 inline dir/sub/c.txt\ndata 2\nc3\n",
            t = next_ts()
        ));
        // :12 evil merge differing from both parents on dir/sub/c.txt
        s.push_str(&format!(
            "commit refs/heads/main\nmark :12\nauthor Alice <alice@test> {t} +0000\ncommitter Alice <alice@test> {t} +0000\ndata 14\nevil merge dir\nfrom :11\nmerge :10\nM 100644 inline dir/sub/c.txt\ndata 2\nc4\n",
            t = next_ts()
        ));
        // :13 rename dir/a.txt -> dir/renamed.txt
        s.push_str(&format!(
            "commit refs/heads/main\nmark :13\nauthor Alice <alice@test> {t} +0000\ncommitter Alice <alice@test> {t} +0000\ndata 14\nrename dir txt\nfrom :12\nD dir/a.txt\nM 100644 inline dir/renamed.txt\ndata 2\na2\n",
            t = next_ts()
        ));
        fast_import(root, &s)?;
        git(root, &["repack", "-adf", "--window=0"])?;

        let queries: &[&[&str]] = &[
            &["log", "-n", "5", "--oneline", "--", "dir"],
            &["log", "-n", "5", "--oneline", "--", "dir/"],
            &["log", "-n", "10", "--format=%H", "--", "dir/a.txt"],
            &[
                "log",
                "-n",
                "10",
                "--format=%H",
                "--",
                "dir/sub/c.txt",
                "other/b.txt",
            ],
            &["log", "-n", "5", "--format=%H", "--", "swap"],
            &[
                "log",
                "-n",
                "5",
                "--first-parent",
                "--format=%H",
                "--",
                "dir",
            ],
            &["log", "-n", "5", "--reverse", "--format=%H", "--", "dir"],
            &["log", "--skip", "2", "-n", "4", "--format=%H", "--", "dir"],
            &["log", "-n", "5", "--grep=dir", "--format=%H", "--", "dir"],
            &[
                "log",
                "-n",
                "5",
                "--author=Alice",
                "--format=%H",
                "--",
                "dir",
            ],
            &["log", "-n", "5", "--format=%H", "--", "nonexistent/path"],
        ];

        // Pass 1: unindexed (no commit-graph).
        for q in queries {
            assert_parity(root, q, &format!("{hash}/unindexed"))?;
        }

        // Pass 2: indexed (commit-graph with changed-path Bloom filters).
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;
        for q in queries {
            assert_parity(root, q, &format!("{hash}/indexed"))?;
        }
    }
    Ok(())
}

#[test]
fn cli_unindexed_pathlog_shallow_clone_parity() -> Result {
    let dir = tempfile::tempdir()?;
    let upstream = dir.path().join("upstream");
    let shallow = dir.path().join("shallow");
    std::fs::create_dir_all(&upstream)?;
    git(&upstream, &["init", "-qb", "main"])?;
    let mut s = String::new();
    for i in 1..=12usize {
        let ts = 1_700_000_000 + i * 60;
        let path = if i % 2 == 0 {
            "dir/f.txt"
        } else {
            "other/g.txt"
        };
        let msg = format!("c{i}\n");
        let body = format!("b{i}\n");
        s.push_str(&format!(
            "commit refs/heads/main\nmark :{i}\ncommitter A <a@b.test> {ts} +0000\ndata {}\n{msg}M 100644 inline {path}\ndata {}\n{body}",
            msg.len(),
            body.len()
        ));
    }
    fast_import(&upstream, &s)?;
    let url = format!("file://{}", upstream.display());
    git(
        dir.path(),
        &[
            "clone",
            "-q",
            "--depth=5",
            &url,
            shallow.to_str().ok_or("utf8")?,
        ],
    )?;
    assert_parity(
        &shallow,
        &[
            "-c",
            "core.commitGraph=false",
            "log",
            "-n",
            "4",
            "--format=%H",
            "--",
            "dir",
        ],
        "shallow-unindexed",
    )?;
    Ok(())
}

#[test]
fn cli_combined_diff_raw_merges_dual_hash_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;

        let mut s = String::new();
        let mut mark = 1usize;
        let mut ts = 1_700_000_000usize;
        s.push_str(&format!(
            "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata 4\nroot\nM 100644 inline a/x.txt\ndata 2\nv0\nM 100644 inline b/y.txt\ndata 2\ny0\n"
        ));
        let mut main_tip = mark;

        for i in 1..=20usize {
            // Side branch commit
            mark += 1;
            ts += 30;
            let sm = format!("side {i}\n");
            let sb = format!("s{i}\n");
            s.push_str(&format!(
                "commit refs/heads/side\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata {}\n{sm}from :{main_tip}\nM 100644 inline a/x.txt\ndata {}\n{sb}",
                sm.len(),
                sb.len()
            ));
            let side_tip = mark;

            // Main branch commit
            mark += 1;
            ts += 30;
            let mm = format!("main {i}\n");
            let mb = format!("m{i}\n");
            s.push_str(&format!(
                "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata {}\n{mm}from :{main_tip}\nM 100644 inline a/x.txt\ndata {}\n{mb}",
                mm.len(),
                mb.len()
            ));
            let left_tip = mark;

            // Merge commit: alternate evil merge, mode change, and clean merge
            mark += 1;
            ts += 30;
            let gm = format!("merge {i}\n");
            let mode = if i % 4 == 0 { "100755" } else { "100644" };
            let body = if i % 3 == 0 {
                format!("m{i}\n")
            } else {
                format!("res{i}\n")
            };
            s.push_str(&format!(
                "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata {}\n{gm}from :{left_tip}\nmerge :{side_tip}\nM {mode} inline a/x.txt\ndata {}\n{body}",
                gm.len(),
                body.len()
            ));
            main_tip = mark;

            // Insert an octopus merge at i == 10 so interspersed octopus merges are tested.
            if i == 10 {
                mark += 1;
                ts += 30;
                s.push_str(&format!(
                    "commit refs/heads/oct2\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata 4\noct2\nfrom :{main_tip}\nM 100644 inline b/y.txt\ndata 3\ny2\n"
                ));
                let p2 = mark;
                mark += 1;
                ts += 30;
                s.push_str(&format!(
                    "commit refs/heads/oct3\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata 4\noct3\nfrom :{main_tip}\nM 100644 inline b/y.txt\ndata 3\ny3\n"
                ));
                let p3 = mark;
                mark += 1;
                ts += 30;
                s.push_str(&format!(
                    "commit refs/heads/main\nmark :{mark}\ncommitter A <a@b.test> {ts} +0000\ndata 7\noctopus\nfrom :{main_tip}\nmerge :{p2}\nmerge :{p3}\nM 100644 inline b/y.txt\ndata 4\ny99\n"
                ));
                main_tip = mark;
            }
        }
        fast_import(root, &s)?;
        git(root, &["repack", "-adf", "--window=0"])?;

        let queries: &[&[&str]] = &[
            &[
                "log",
                "--raw",
                "--no-abbrev",
                "--no-renames",
                "-c",
                "--merges",
                "-n",
                "20",
                "HEAD",
            ],
            &[
                "log",
                "--raw",
                "--no-abbrev",
                "--no-renames",
                "--cc",
                "--merges",
                "-n",
                "20",
                "HEAD",
            ],
            &[
                "log",
                "--raw",
                "--no-renames",
                "-c",
                "--merges",
                "-n",
                "20",
                "HEAD",
            ],
            &[
                "log",
                "--raw",
                "--no-abbrev",
                "--no-renames",
                "-c",
                "-n",
                "25",
                "HEAD",
            ],
        ];

        for q in queries {
            assert_parity(root, q, &format!("{hash}/unindexed"))?;
        }
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;
        for q in queries {
            assert_parity(root, q, &format!("{hash}/indexed"))?;
        }
    }
    Ok(())
}
