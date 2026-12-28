//! Differential tests for range cuts, best bases and path simplification.
use crate::support::{Result, git, same};
use crate::w50_read_hotspot_audit::{import, init};
use std::{fs, io::Write, path::Path};

fn history(root: &Path) -> Result {
    // x and y are criss-cross merges. x predates both parents. The
    // octopus merge at main changes other paths but keeps x's init tree.
    let mut input = Vec::new();
    for (i, (name, time, parents, file)) in [
        ("base", 10, &[][..], "init/main.c"),
        ("left", 40, &[1], "init/main.c"),
        ("right", 30, &[1], "other"),
        ("x", 20, &[2, 3], "other"),
        ("y", 60, &[3, 2], "init/main.c"),
        ("third", 15, &[1], "extra"),
        ("main", 70, &[4, 5, 6], "other"),
        ("main", 72, &[7], "init/main.c"),
        ("island", 38, &[], "other"),
    ]
    .into_iter()
    .enumerate()
    {
        let mark = i + 1;
        writeln!(
            input,
            "commit refs/heads/{name}\nmark :{mark}\ncommitter A <a@a> {} +0000\ndata 1\n{mark}",
            1700000000 + time
        )?;
        for (n, parent) in parents.iter().enumerate() {
            let edge = if n == 0 { "from" } else { "merge" };
            writeln!(input, "{edge} :{parent}")?;
        }
        writeln!(input, "M 100644 inline {file}\ndata 1\n{mark}\n")?;
    }
    import(root, &input)?;
    git(root, &["tag", "-am", "release", "v1", "left"])?;
    Ok(())
}

fn parity(root: &Path) -> Result {
    for args in [
        "rev-list --first-parent HEAD~3..HEAD",
        "rev-list --first-parent --parents y..HEAD",
        "rev-list --first-parent --boundary HEAD~2..HEAD",
        "rev-list --first-parent --max-count=2 island..HEAD",
        "rev-list --first-parent --reverse --skip=1 HEAD ^third ^y",
        "rev-list --first-parent --count --merges HEAD ^right ^third",
        "rev-list --first-parent --exclude-first-parent-only --count y..main",
        "rev-list --count v1..HEAD",
        "rev-list --count --no-merges HEAD ^third ^right ^island",
        "merge-base x y",
        "merge-base --all x y",
        "merge-base --all x y third",
        "merge-base --octopus x y third",
        "merge-base --independent left x main",
        "merge-base --is-ancestor left x",
        "merge-base --is-ancestor y x",
        "merge-base x island",
        "log --date-order -n 6 --oneline",
        "log --date-order -n 3 --oneline -- init/main.c",
        "log -n 3 --oneline -- init/main.c",
        "log --first-parent --oneline -- init/",
        "log --format=%H -- other",
        "log --format=%H -- init/main.c extra",
    ] {
        same(root, &args.split_ascii_whitespace().collect::<Vec<_>>())?;
    }
    Ok(())
}

#[test]
fn skewed_criss_cross_and_octopus() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        history(root)?;
        parity(root)?;
        let graph = root.join(".git/objects/info/commit-graph");
        for (generation, bloom) in [("1", false), ("2", true)] {
            git(
                root,
                &["config", "commitGraph.generationVersion", generation],
            )?;
            let changed = if bloom {
                "--changed-paths"
            } else {
                "--no-changed-paths"
            };
            git(root, &["commit-graph", "write", "--reachable", changed])?;
            let raw = fs::read(&graph)?;
            let chunks = &raw[8..8 + 12 * usize::from(raw[6])];
            for id in [b"BIDX", b"BDAT", b"GDA2"] {
                assert_eq!(
                    chunks.as_chunks::<12>().0.iter().any(|c| &c[..4] == id),
                    bloom
                );
            }
            parity(root)?;
        }
        // Effective edges take precedence over a still-present graph.
        let cut = git(root, &["rev-parse", "x"])?.stdout;
        let shallow = root.join(".git/shallow");
        fs::write(&shallow, &cut)?;
        same(root, &["merge-base", "--all", "x", "y"])?;
        same(root, &["rev-list", "--first-parent", "left..HEAD"])?;
        same(root, &["log", "--date-order", "-n", "5", "--oneline"])?;
        fs::remove_file(shallow)?;
        let grafts = root.join(".git/info/grafts");
        fs::write(&grafts, cut)?;
        same(root, &["rev-list", "--count", "left..HEAD"])?;
        same(root, &["rev-list", "--first-parent", "left..HEAD"])?;
        fs::remove_file(grafts)?;
        git(root, &["config", "commitGraph.readChangedPaths", "false"])?;
        same(root, &["log", "--oneline", "--", "init/main.c"])?;
        git(root, &["config", "core.commitGraph", "false"])?;
        same(root, &["rev-list", "--first-parent", "HEAD~2..HEAD"])?;
    }
    Ok(())
}
