//! Linux history and presentation regressions on small independent repositories.
use crate::support::{Result, git, same};
use crate::w50_read_hotspot_audit::{import, init};
use std::{fs, io::Write};

#[test]
fn padding_columns_truncation_and_describe() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        for (i, subject) in ["ab", "a界bcd界yz", "abcdefghi", "🦀e\u{301}lan"]
            .iter()
            .enumerate()
        {
            git(root, &["commit", "-qm", subject, "--allow-empty"])?;
            if i == 0 {
                git(root, &["tag", "-am", "release", "v1"])?;
            }
            if i == 2 {
                git(root, &["tag", "local"])?;
            }
        }
        same(
            root,
            &["log", "--graph", "--format=A%>|(10)%an%nB%><|(14)%s!"],
        )?;
        for text in [
            "%h|%<(20,trunc)%s",
            "%<(5,trunc)%s|%>(5,ltrunc)%s|%><(5,mtrunc)%s",
            "%<(9)%s|%>(10)%s|%><(11)%s",
            "界%<|(7,trunc)%s%n%an%>|(11,ltrunc)%s%nA%><|(8,mtrunc)%s",
            "%<(4,trunc)%s|%<(4,ltrunc)%s|%<(4,mtrunc)%s|%<(2,trunc)%s",
            "%<(6)%e|%>(5)%x41|%<(8)%an|%<(0)%s|%<(3,bad)%s",
            "%H %(describe:tags) %(describe) %(describe:tags,abbrev=10)",
            "%(describe:match=v*) %(describe:tags,exclude=loc*,abbrev=0) %(describe:tags,match=no*)",
            "%<(15,trunc)%(describe:tags)|%(describe:tags,abbrev=4)",
        ] {
            same(
                root,
                &["log", "-n", "5", &format!("--format={text}"), "HEAD"],
            )?;
        }
    }
    Ok(())
}

#[test]
fn decoration_globs_and_precedence() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    git(root, &["commit", "--allow-empty", "-qm", "root"])?;
    for name in ["v6.18", "v6.18.2", "v6.18.10", "other/nested"] {
        git(root, &["tag", "-am", name, name])?;
    }
    git(root, &["branch", "topic"])?;
    git(root, &["update-ref", "refs/custom/test", "HEAD"])?;
    git(root, &["pack-refs", "--all"])?;
    same(root, &["tag", "-l", "--sort=-v:refname", "v6.18*"])?;
    same(
        root,
        &[
            "log",
            "-n",
            "5",
            "--decorate=short",
            "--decorate-refs=refs/tags/v6.18*",
            "--format=%H%d",
            "v6.18",
        ],
    )?;
    for flags in [
        &["--decorate-refs=tags/other"][..],
        &[
            "--decorate-refs=tags/*",
            "--decorate-refs-exclude=tags/v6.18.*",
        ],
        &["--decorate-refs=HEAD", "--decorate-refs=heads/*"],
        &["--decorate-refs=heads"],
        &["--decorate-refs=HEAD"],
        &["--decorate-refs-exclude=HEAD"],
        &["--decorate-refs-exclude=refs/heads/main"],
        &[
            "--decorate-refs=refs/*",
            "--decorate-refs-exclude=tags",
            "--decorate-refs-exclude=heads/topic",
        ],
    ] {
        same(
            root,
            &[&["log", "--format=%D|%d", "--decorate=full"][..], flags].concat(),
        )?;
    }
    git(root, &["config", "--add", "log.excludeDecoration", "tags"])?;
    git(
        root,
        &["config", "--add", "log.excludeDecoration", "heads/topic"],
    )?;
    same(root, &["log", "--format=%D"])?;
    same(root, &["log", "--format=%D", "--decorate-refs=tags/v*"])?;
    same(
        root,
        &["-c", "log.excludeDecoration=HEAD", "log", "--format=%D"],
    )?;
    Ok(())
}

#[test]
fn line_prefix_follows_renames_and_skips_unchanged_ranges() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        for i in 0..9 {
            let path = if i < 5 { "first" } else { "last" };
            if i == 5 {
                git(root, &["mv", "first", "last"])?;
            }
            fs::write(
                root.join(path),
                format!("line {}\nsecond\nthird\nend {i}\n", i / 3),
            )?;
            git(root, &["add", path])?;
            git(root, &["commit", "-qm", &format!("edit {i}")])?;
        }
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;
        for args in [
            &["log", "-n", "3", "-L", "1,2:last", "HEAD"][..],
            &[
                "log",
                "--skip=1",
                "-n",
                "1",
                "--format=%H",
                "-L",
                "1,2:last",
                "HEAD",
            ],
            &[
                "log",
                "-n",
                "2",
                "--no-patch",
                "--format=%H",
                "-L",
                "1,1:last",
            ],
        ] {
            same(root, args)?;
        }
    }
    Ok(())
}

#[test]
fn ancestry_path_criss_cross_octopus_and_multiple_bottoms() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        let mut stream = Vec::new();
        // A fork, two independent merges of the same tips and an octopus
        // with a third branch unrelated to either bottom.
        for (i, parents) in [
            &[][..],
            &[1],
            &[1],
            &[2, 3],
            &[3, 2],
            &[1],
            &[4, 5, 6],
            &[7],
        ]
        .into_iter()
        .enumerate()
        {
            let mark = i + 1;
            write!(
                stream,
                "commit refs/heads/main\nmark :{mark}\ncommitter Test <test@example.invalid> {} +0000\ndata 2\n{mark}\n",
                1700000000 + i
            )?;
            for (j, parent) in parents.iter().enumerate() {
                writeln!(
                    stream,
                    "{} :{parent}",
                    if j == 0 { "from" } else { "merge" }
                )?;
            }
            writeln!(stream)?;
        }
        let ids = import(root, &stream)?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--split=no-merge"],
        )?;
        for bottom in &ids[..7] {
            same(
                root,
                &[
                    "log",
                    "--ancestry-path",
                    "--format=%H",
                    &format!("{bottom}..HEAD"),
                ],
            )?;
        }
        same(
            root,
            &[
                "log",
                "--ancestry-path",
                "--format=%H",
                "HEAD",
                &format!("^{}", ids[1]),
                &format!("^{}", ids[5]),
            ],
        )?;
        same(root, &["merge-base", "--is-ancestor", &ids[5], "HEAD"])?;
        same(
            root,
            &["rev-list", "--first-parent", "--count", "HEAD~3..HEAD"],
        )?;
        same(
            root,
            &[
                "rev-list",
                "--first-parent",
                "--count",
                &format!("{}..HEAD", ids[5]),
            ],
        )?;
        for layout in ["--pretty=raw", "--pretty=fuller", "--format=%h|%s"] {
            same(root, &["log", "-n", "2", layout])?;
        }
        git(root, &["tag", "branch-a", &ids[1]])?;
        git(root, &["tag", "branch-b", &ids[3]])?;
        same(root, &["log", "-n", "5", "--format=%H %(describe:tags)"])?;
    }
    Ok(())
}
