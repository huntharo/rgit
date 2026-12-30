//! Wave 15. Verify work as well as the bytes returned by the CLI.
use crate::support::{Result, git, git_command, same};
use rgit_core::store::{hotpath_counters, reset_hotpath_counters};
use std::{fs, io::Write, process::Stdio};

#[test]
fn shared_graph_work_is_independent_of_alias_count() -> Result {
    for hash in ["sha1", "sha256"] {
        let temp = tempfile::tempdir()?;
        let src = temp.path();
        git(
            src,
            &["init", "-qb", "main", &format!("--object-format={hash}")],
        )?;
        fs::write(src.join("file"), "data")?;
        git(src, &["add", "file"])?;
        git(src, &["commit", "-qm", "base"])?;
        git(src, &["tag", "-am", "first", "start"])?;
        git(src, &["tag", "-am", "tree", "tree", "HEAD^{tree}"])?;
        git(src, &["tag", "data", "HEAD:file"])?;
        git(src, &["branch", "side"])?;
        for _ in 0..16 {
            git(src, &["commit", "--allow-empty", "-qm", "advance"])?;
        }
        git(src, &["checkout", "-q", "side"])?;
        git(src, &["commit", "--allow-empty", "-qm", "side"])?;
        git(src, &["checkout", "-q", "main"])?;
        git(src, &["gc", "-q"])?;
        git(src, &["commit-graph", "write", "--reachable"])?;
        git(
            src,
            &["clone", "-q", "--shared", "--bare", ".", "shared.git"],
        )?;
        let dir = src.join("shared.git");
        let root = dir.as_path();
        let mut previous = None;
        let mut count = 0;
        for n in [8, 16, 32] {
            let mut child = git_command(root)
                .args(["update-ref", "--stdin"])
                .stdin(Stdio::piped())
                .spawn()?;
            let mut input = child.stdin.take().ok_or("stdin")?;
            for i in count..n {
                writeln!(input, "create refs/heads/b-{i} start^{{commit}}")?;
                writeln!(input, "create refs/tags/t-{i} start")?;
            }
            drop(input);
            assert!(child.wait()?.success());
            count = n;
            let mut measured = Vec::new();
            for flag in ["--merged", "--no-merged", "--contains", "--no-contains"] {
                reset_hotpath_counters();
                same(
                    root,
                    &[
                        "for-each-ref",
                        flag,
                        if flag.ends_with("contains") {
                            "start"
                        } else {
                            "HEAD"
                        },
                    ],
                )?;
                let w = hotpath_counters();
                assert!(
                    w.graph_visited_nodes > 0 && w.odb_commit_reads <= 6,
                    "{flag} {w:?}"
                );
                measured.push((w.graph_visited_nodes, w.odb_commit_reads, w.object_reads));
            }
            if let Some(before) = previous.replace(measured.clone()) {
                assert_eq!(before, measured);
            }
        }
        for options in [
            ["--merged=main", "--merged=side", "--no-merged=start"],
            ["--no-merged=main", "--no-merged=side", "--contains=start"],
            ["--contains=side", "--contains=main", "--no-contains=side"],
        ] {
            same(root, &["for-each-ref", options[0], options[1], options[2]])?;
        }
    }
    Ok(())
}
