//! Linux history reproducers on small, independent Git repositories.
use crate::support::{Result, git, git_command, in_process, same};
use crate::w50_read_hotspot_audit::{import, init};
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

fn merge(root: &Path) -> Result<Vec<String>> {
    import(
        root,
        b"commit refs/heads/main
mark :1
committer Test <t@example.com> 1700000000 +0000
data 4
base
M 100644 inline init/main.c
data 14
stable
before

commit refs/heads/topic
mark :2
committer Test <t@example.com> 1700000001 +0000
data 4
side
from :1
M 100644 inline lib/b
data 2
b

commit refs/heads/main
mark :3
committer Test <t@example.com> 1700000002 +0000
data 4
left
from :1
M 100644 inline src/a
data 2
a

commit refs/heads/main
mark :4
committer Test <t@example.com> 1700000003 +0000
data 5
merge
from :3
merge :2
M 100644 inline lib/b
data 2
b

M 100644 inline init/main.c
data 13
stable
after

",
    )
}

#[test]
fn split_merge_pages_headers_filters_and_mode_overrides() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        merge(root)?;
        for flags in [
            "-m --name-status --format=%H HEAD",
            "-m --name-only --format=%H|%P|%s",
            "-m --stat -p --format=%H",
            "-m --stat --pretty=raw",
            "-m --oneline --parents --decorate --name-status",
            "-m --oneline --graph --name-status",
            "-m --graph --format=%H --name-only",
            "-m --dirstat=files,0 --format=%H",
            "-m --dirstat=lines,0 --format=%H",
            "-m --dirstat --format=%H",
            "-m --first-parent -p --stat",
            "-m --first-parent --name-status --format=%P",
            "-m --diff-filter=M --name-status --format=%H",
            "-m --diff-filter=A --name-only --format=%H -- src",
            "-m --diff-filter=D --name-status --format=%H",
            "-m --diff-filter=A --oneline",
            "-m --diff-filter=M --stat",
            "-m --oneline",
            "-m -c -p --format=%H",
            "-m --cc -p --format=%H",
            "-m -c --name-status --oneline",
            "--cc -m --name-status --oneline",
            "-c -m -p --oneline",
            "-m --name-only --format=%H -- lib",
            "-m --name-status --format=%H -- src",
        ] {
            let mut args = vec!["log", "-n", "1"];
            args.extend(flags.split_ascii_whitespace());
            same(root, &args)?;
        }
        same(
            root,
            &["log", "-m", "-n", "2", "--name-status", "--format=%s"],
        )?;
        // An unchanged parent contributes no duplicate section. If all
        // parents match, Git retains one header unless a filter rejected it.
        let empty = git(
            root,
            &[
                "commit-tree",
                "HEAD^{tree}",
                "-p",
                "HEAD",
                "-p",
                "topic",
                "-m",
                "empty",
            ],
        )?;
        let empty = std::str::from_utf8(&empty.stdout)?.trim();
        let both = git(
            root,
            &[
                "commit-tree",
                "HEAD^{tree}",
                "-p",
                "HEAD",
                "-p",
                empty,
                "-m",
                "both",
            ],
        )?;
        let both = std::str::from_utf8(&both.stdout)?.trim();
        for id in [empty, both] {
            same(
                root,
                &["log", "-n", "1", "-m", "--name-status", "--oneline", id],
            )?;
            same(
                root,
                &[
                    "log",
                    "-n",
                    "1",
                    "-m",
                    "--name-status",
                    "--oneline",
                    "--diff-filter=A",
                    id,
                ],
            )?;
        }
    }
    Ok(())
}

fn annotate(root: &Path, args: &[&str], input: &[u8]) -> Result {
    let mut child = git_command(root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("stdin")?.write_all(input)?;
    let expected = child.wait_with_output()?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command
        .current_dir(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"));
    let actual = in_process(&command, input)?;
    assert!(expected.status.success());
    assert_eq!(actual.status.code(), expected.status.code(), "{args:?}");
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    // Older fixture generators predate the Git 2.56 deprecation.
    if !expected.stderr.is_empty() || !args.contains(&"--stdin") {
        assert_eq!(actual.stderr, expected.stderr, "{args:?}");
    }
    Ok(())
}

#[test]
fn history_queries_with_split_graph_and_newer_tip() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        let ids = merge(root)?;
        git(root, &["tag", "-am", "release", "v6.18", "HEAD~2"])?;
        git(root, &["tag", "other", "HEAD"])?;
        git(
            root,
            &[
                "commit-graph",
                "write",
                "--reachable",
                "--changed-paths",
                "--split",
            ],
        )?;
        git(root, &["read-tree", "HEAD"])?;
        git(root, &["commit", "-qm", "new", "--allow-empty"])?;
        let head = git(root, &["rev-parse", "HEAD", "v6.18"])?;
        let mut input = head.stdout;
        for id in ids.iter().rev().chain(&ids) {
            writeln!(
                input,
                "commit {id} {} A{id}A {id}b",
                id.to_ascii_uppercase()
            )?;
        }
        write!(input, "missing {} and {}", "0".repeat(ids[0].len()), ids[0])?;
        for pass in 0..2 {
            if pass == 1 {
                git(root, &["repack", "-ad"])?;
                git(
                    root,
                    &[
                        "commit-graph",
                        "write",
                        "--reachable",
                        "--changed-paths",
                        "--split=no-merge",
                    ],
                )?;
            }
            for mode in ["--stdin", "--annotate-stdin"] {
                annotate(root, &["name-rev", "--tags", mode], &input)?;
                annotate(
                    root,
                    &["name-rev", "--tags", mode, "--name-only", "--exclude=other"],
                    &input,
                )?;
            }
            for args in [
                &[
                    "blame",
                    "--reverse",
                    "HEAD~3..HEAD",
                    "-L",
                    "1,2",
                    "--",
                    "init/main.c",
                ][..],
                &[
                    "blame",
                    "--reverse",
                    "--first-parent",
                    "HEAD~3..HEAD",
                    "--",
                    "init/main.c",
                ],
                &[
                    "describe",
                    "--tags",
                    "--long",
                    "--abbrev=10",
                    "--match",
                    "v6.18*",
                    "HEAD",
                ],
                &["log", "-n", "2", "--pretty=raw", "HEAD"],
                &[
                    "log",
                    "-n",
                    "5",
                    "--decorate=short",
                    "--decorate-refs=refs/tags/v6.18*",
                    "v6.18",
                ],
                &["log", "-n", "3", "--date=format:%Y/%m/%d", "HEAD"],
                &["log", "-n", "20", "--date-order", "HEAD"],
                &[
                    "log",
                    "-n",
                    "2",
                    "-m",
                    "--name-status",
                    "--format=%H",
                    "HEAD",
                ],
            ] {
                same(root, args)?;
            }
        }
    }
    Ok(())
}
