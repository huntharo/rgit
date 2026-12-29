//! Black-box parity for `rev-parse` operands made of dots, and for ranged
//! logs and counts above a commit-graph.
use crate::support::{Result, git, git_command, rgit, rgit_subprocess};
use crate::w50_read_hotspot_audit::{import, init};
use std::{fs, io::Write, path::Path};

/// Operands that are a range, a path or neither, by where they are read.
const OPERANDS: &[&str] = &[
    "..",
    "...",
    "HEAD..",
    "..HEAD",
    "HEAD...",
    "...HEAD",
    ".",
    "./",
    "../",
    "../..",
    "nosuch",
    "-- ..",
    "HEAD -- ..",
    ".. HEAD",
    "HEAD ..",
    "sub",
    "..sub",
    "../sub",
    "../f",
    "HEAD../",
    "HEAD/",
    "objects/",
    "nosuch/",
    "HEAD..nosuch",
    "nosuch..HEAD",
    "nosuch..",
    "..nosuch",
    "nosuch...HEAD",
    "HEAD...nosuch",
    "HEAD..HEAD",
    "HEAD...HEAD",
    ".. ..",
    "... HEAD",
    "--verify ..",
    "--verify HEAD..",
    "-q --verify ..",
    "-q nosuch..HEAD",
    "-q nosuch..HEAD -- .",
    "-q --verify nosuch..HEAD",
    "-q nosuch",
    "-q HEAD..",
    "--short ..",
    "--symbolic ..",
    "--symbolic HEAD..",
    "--revs-only ..",
    "--no-revs ..",
    "--flags ..",
    "--no-flags ..",
    "--sq ..",
    "--default HEAD ..",
    "--default HEAD .. .",
    "--default HEAD",
    "--prefix sub/ ..",
    "--prefix sub/ -- ..",
    "HEAD^..",
    "..HEAD^",
    "HEAD^...HEAD",
    "HEAD^..HEAD -- ..",
    "refs/../HEAD",
    "HEAD:sub/..f",
    "^HEAD",
    "^..",
    "^...",
    "....",
    ".....",
    "HEAD....",
    "a..b..c",
    "HEAD..HEAD..HEAD",
    "HEAD . nosuch",
    ". HEAD",
];

fn worktree(hash: &str) -> Result<tempfile::TempDir> {
    let dir = init(hash)?;
    let root = dir.path();
    fs::create_dir(root.join("sub"))?;
    for (file, message) in [("f", "one"), ("sub/f", "two")] {
        fs::write(root.join(file), message)?;
        git(root, &["add", file])?;
        git(root, &["commit", "-qm", message])?;
    }
    git(root, &["clone", "-q", "--bare", ".", "bare.git"])?;
    Ok(dir)
}

#[test]
fn rev_parse_reads_dots_as_git_does() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = worktree(hash)?;
        let root = dir.path();
        let mut differences = Vec::new();
        for place in ["", "sub", ".git", "bare.git"] {
            let at = root.join(place);
            for operands in OPERANDS {
                let mut args = vec!["rev-parse"];
                args.extend(operands.split(' '));
                let expected = git_command(&at).args(&args).output()?;
                let actual = rgit_subprocess(&at, &args)?;
                // What is printed before a failure is part of the answer.
                if actual.status.code() != expected.status.code()
                    || actual.stdout != expected.stdout
                    || actual.stderr != expected.stderr
                {
                    differences.push(format!(
                        "[{hash} {place:?}] rev-parse {operands}\n  git:  {:?} {:?} {:?}\n  rgit: {:?} {:?} {:?}",
                        expected.status.code(),
                        String::from_utf8_lossy(&expected.stdout),
                        String::from_utf8_lossy(&expected.stderr),
                        actual.status.code(),
                        String::from_utf8_lossy(&actual.stdout),
                        String::from_utf8_lossy(&actual.stderr),
                    ));
                }
            }
        }
        assert!(
            differences.is_empty(),
            "{} differences\n{}",
            differences.len(),
            differences.join("\n")
        );
    }
    Ok(())
}

/// The parent directory is a path. Nothing about it is an error.
#[test]
fn rev_parse_of_the_parent_directory_succeeds() -> Result {
    let dir = worktree("sha1")?;
    for place in ["", "sub", ".git", "bare.git"] {
        let out = rgit_subprocess(&dir.path().join(place), &["rev-parse", ".."])?;
        assert_eq!(out.status.code(), Some(0), "{place}: {out:?}");
        assert_eq!(out.stdout, b"..\n", "{place}");
        assert!(out.stderr.is_empty(), "{place}: {out:?}");
    }
    Ok(())
}

/// Two merges of the same parents in opposite order, an octopus above them,
/// a branch that repeats a change of another, and an unrelated history.
/// Several dates run backwards.
fn tangled(root: &Path) -> Result {
    let mut stream = Vec::new();
    for (index, (name, time, parents, file, content)) in [
        ("root", 5, &[][..], "init/main.c", "1"),
        ("a", 70, &[1], "init/main.c", "2"),
        ("b", 30, &[1], "other", "3"),
        ("x", 17, &[2, 3], "other", "4"),
        ("y", 55, &[3, 2], "init/main.c", "5"),
        ("z", 90, &[1], "third", "same"),
        ("main", 40, &[4, 5, 6], "other", "7"),
        ("main", 65, &[7], "init/main.c", "8"),
        ("island", 75, &[], "other", "9"),
        ("twin", 20, &[2], "third", "same"),
        ("twin", 95, &[10], "fourth", "11"),
    ]
    .into_iter()
    .enumerate()
    {
        let mark = index + 1;
        writeln!(
            stream,
            "commit refs/heads/{name}\nmark :{mark}\nauthor A <a@a> {} +0000\ncommitter A <a@a> {} +0000\ndata 1\n{}",
            1700010000 - mark,
            1700000000 + time,
            mark % 10
        )?;
        for (nth, parent) in parents.iter().enumerate() {
            let edge = if nth == 0 { "from" } else { "merge" };
            writeln!(stream, "{edge} :{parent}")?;
        }
        writeln!(
            stream,
            "M 100644 inline {file}\ndata {}\n{content}\n",
            content.len()
        )?;
    }
    import(root, &stream)?;
    git(root, &["tag", "-a", "-m", "annotated", "v1", "a"])?;
    git(root, &["tag", "light", "y"])?;
    Ok(())
}

const QUERIES: &[&[&str]] = &[
    &["merge-base", "x", "y"],
    &["merge-base", "--all", "x", "y"],
    &["merge-base", "--all", "y", "x"],
    &["merge-base", "--all", "main", "twin"],
    &["merge-base", "--all", "v1", "light"],
    &["merge-base", "main", "island"],
    &["merge-base", "--octopus", "x", "y", "z"],
    &["merge-base", "--is-ancestor", "a", "main"],
    &["rev-list", "--topo-order", "-n", "5", "main"],
    &["rev-list", "--left-right", "--count", "x...y"],
    &["rev-list", "--left-right", "--count", "main...twin"],
    &["rev-list", "--left-right", "--count", "v1...light"],
    &["rev-list", "--left-right", "--count", "main...island"],
    &["rev-list", "--left-right", "--count", "main...main"],
    &["rev-list", "--left-right", "--count", "a...main"],
    &["rev-list", "--count", "main...twin"],
    &["rev-list", "--count", "twin..main"],
    &["rev-list", "--left-right", "main...twin"],
    &["rev-list", "--left-right", "--cherry-mark", "main...twin"],
    &[
        "rev-list",
        "--left-right",
        "--cherry-mark",
        "--count",
        "main...twin",
    ],
    &["rev-list", "--cherry-mark", "--count", "main...twin"],
    &["rev-list", "--cherry-mark", "--count", "a...main"],
    &[
        "rev-list",
        "--cherry-pick",
        "--right-only",
        "--count",
        "main...twin",
    ],
    &[
        "rev-list",
        "--cherry-pick",
        "--left-only",
        "--count",
        "main...twin",
    ],
    &["rev-list", "--left-only", "--count", "main...twin"],
    &["rev-list", "--boundary", "b..main"],
    &["rev-list", "--boundary", "--left-right", "x...y"],
    &["rev-list", "--ancestry-path", "a..main"],
    &["log", "--left-right", "--format=%m %H", "x...y"],
    &[
        "log",
        "--left-right",
        "-n",
        "3",
        "--format=%m %H",
        "main...twin",
    ],
    &[
        "log",
        "--cherry-mark",
        "--left-right",
        "-n",
        "20",
        "--format=%m %H",
        "main...twin",
    ],
    &[
        "log",
        "--cherry-mark",
        "--left-right",
        "-n",
        "20",
        "--format=%m %H",
        "v1...light",
    ],
    &[
        "log",
        "--cherry-pick",
        "--left-right",
        "--format=%m %H",
        "main...twin",
    ],
    &["log", "--cherry", "--format=%H", "main...twin"],
    &["log", "--boundary", "--format=%m %H", "b..main"],
    &["log", "--boundary", "-n", "2", "--format=%m %H", "b..main"],
    &["log", "--boundary", "--format=%m %H", "twin..main"],
    &[
        "log",
        "--boundary",
        "--left-right",
        "--format=%m %H",
        "main...twin",
    ],
    &[
        "log",
        "--boundary",
        "--topo-order",
        "--format=%m %H",
        "a..main",
    ],
    &[
        "log",
        "--boundary",
        "--date-order",
        "--format=%m %H",
        "a..main",
    ],
    &[
        "log",
        "--boundary",
        "--reverse",
        "--format=%m %H",
        "a..main",
    ],
    &["log", "--oneline", "--boundary", "x..main"],
    &["log", "--ancestry-path", "--format=%H", "a..main"],
    &[
        "log",
        "--simplify-by-decoration",
        "-n",
        "20",
        "--format=%H %D",
        "main",
    ],
    &[
        "log",
        "--simplify-by-decoration",
        "-n",
        "2",
        "--format=%H %D",
        "main",
    ],
    &["log", "--simplify-by-decoration", "--format=%H %D", "--all"],
    &[
        "log",
        "--simplify-by-decoration",
        "--format=%H %D",
        "b..main",
    ],
    &[
        "log",
        "-n",
        "50",
        "--format=%H",
        "main",
        "--",
        "init/main.c",
    ],
    &["rev-list", "twin..main", "--", "init/main.c"],
    &["rev-list", "--count", "twin..main", "--", "init/main.c"],
    &["merge-tree", "--write-tree", "x", "y"],
    &["merge-tree", "--write-tree", "main", "twin"],
];

#[test]
fn ranged_history_queries_match_git() -> Result {
    let mut differences = Vec::new();
    for hash in ["sha1", "sha256"] {
        // No commit-graph, each generation format, and a file that stops
        // below the newest commits.
        for graph in ["none", "1", "2", "partial"] {
            let dir = init(hash)?;
            let root = dir.path();
            tangled(root)?;
            match graph {
                "none" => {}
                "partial" => {
                    let mut child = git_command(root)
                        .args(["commit-graph", "write", "--stdin-commits"])
                        .stdin(std::process::Stdio::piped())
                        .spawn()?;
                    let tips = git(root, &["rev-parse", "x", "y", "z"])?.stdout;
                    child.stdin.take().ok_or("stdin")?.write_all(&tips)?;
                    assert!(child.wait()?.success());
                }
                version => {
                    git(root, &["config", "commitGraph.generationVersion", version])?;
                    git(root, &["repack", "-adq"])?;
                    git(
                        root,
                        &["commit-graph", "write", "--reachable", "--changed-paths"],
                    )?;
                }
            }
            for query in QUERIES {
                let expected = git_command(root).args(*query).output()?;
                let actual = rgit(root, query)?;
                if actual.status.code() != expected.status.code()
                    || actual.stdout != expected.stdout
                    || (expected.status.success() && !actual.stderr.is_empty())
                {
                    differences.push(format!(
                        "[{hash} graph={graph}] {query:?}\n  git:  {:?}\n{}  rgit: {:?} {}\n{}",
                        expected.status.code(),
                        String::from_utf8_lossy(&expected.stdout),
                        actual.status.code(),
                        String::from_utf8_lossy(&actual.stderr),
                        String::from_utf8_lossy(&actual.stdout),
                    ));
                }
            }
        }
    }
    assert!(
        differences.is_empty(),
        "{} differences\n{}",
        differences.len(),
        differences.join("\n")
    );
    Ok(())
}
