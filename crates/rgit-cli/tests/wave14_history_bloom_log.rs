use crate::support::{Result, git, same};
use crate::w50_read_hotspot_audit::init;
use std::{fs, path::Path};

fn commit(root: &Path, name: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", name])?;
    Ok(())
}

#[test]
fn literal_history_and_follow_stat_cross_split_layers() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        fs::create_dir(root.join("tools"))?;
        fs::write(root.join("tools/a"), b"one\ntwo\n")?;
        commit(root, "first")?;
        git(root, &["mv", "tools/a", "tools/b"])?;
        commit(root, "rename")?;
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
        fs::write(root.join("noise"), "other")?;
        commit(root, "noise")?;
        git(root, &["mv", "tools/b", "tools/c"])?;
        commit(root, "rename again")?;
        fs::write(root.join("tools/c"), "one\nthree\n")?;
        commit(root, "edit")?;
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
        same(
            root,
            &["log", "--stat", "--follow", "HEAD", "--", "tools/c"],
        )?;
        same(
            root,
            &["rev-list", "--topo-order", "-3", "HEAD", "--", "tools"],
        )?;
        same(
            root,
            &["rev-list", "-3", "HEAD", "--", "tools/a", "tools/c"],
        )?;
        same(root, &["log", "--numstat"])?;
        same(root, &["log", "--numstat", "--follow", "--", "tools/c"])?;
        same(root, &["log", "--numstat", "-p", "-1"])?;
        same(root, &["log", "--raw"])?;
        same(root, &["log", "--raw", "--no-abbrev", "--no-renames"])?;
        for cmd in ["log", "rev-list"] {
            same(
                root,
                &[cmd, "--ignore-missing", "missing", "HEAD", "^absent"],
            )?;
            same(root, &[cmd, "--ignore-missing", "missing"])?;
            same(root, &[cmd, "--ignore-missing", "missing..HEAD", "HEAD~1"])?;
        }
    }
    Ok(())
}

#[test]
fn combined_raw_includes_all_parent_modes_and_ids() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        fs::write(root.join("a"), "base\n")?;
        commit(root, "base")?;
        git(root, &["checkout", "-qb", "side"])?;
        fs::write(root.join("side"), "side\n")?;
        commit(root, "side")?;
        git(root, &["checkout", "-q", "main"])?;
        fs::write(root.join("main"), "main\n")?;
        commit(root, "main")?;
        git(root, &["merge", "--no-commit", "side"])?;
        fs::write(root.join("a"), "merged\n")?;
        fs::write(root.join("extra"), "added\n")?;
        commit(root, "merge")?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;
        same(root, &["log", "--stat", "--follow", "HEAD", "--", "main"])?;
        same(root, &["log", "--raw", "-m"])?;
        for flag in ["-c", "--cc"] {
            same(
                root,
                &[
                    "log",
                    "--raw",
                    "--no-abbrev",
                    "--no-renames",
                    flag,
                    "--merges",
                    "HEAD~2..HEAD",
                ],
            )?;
            same(root, &["log", "--raw", flag, "--merges"])?;
        }
        same(
            root,
            &[
                "rev-list",
                "--topo-order",
                "-3",
                "HEAD",
                "--",
                "main",
                "side",
            ],
        )?;
    }
    Ok(())
}

#[test]
fn line_function_uses_attributes_and_header_boundaries() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    git(root, &["config", "diff.sections.xfuncname", "^@@ .*"])?;
    fs::write(
        root.join(".gitattributes"),
        "*.txt diff=sections\n*.py diff=python\n",
    )?;
    for word in ["first", "second"] {
        fs::write(
            root.join("t.txt"),
            format!("@@ one\nintro\n@@ chosen\nplain\n{word}\n@@ next\nafter\n"),
        )?;
        fs::write(
            root.join("t.py"),
            format!(
                "class X:\n    def chosen(self):\n        return '{word}'\n\n    def next(self):\n        pass\n"
            ),
        )?;
        fs::write(
            root.join("t.c"),
            format!("int chosen(void)\n{{\n  return {word};\n}}\n\nint next(void);\n"),
        )?;
        // The following header also changes. Its old line belongs in
        // the clipped hunk, but the new header is outside the function.
        fs::write(
            root.join("boundary.c"),
            format!(
                "older\n  x\n  x\n  x\n  x\n  x\n  x\nprev\n  x\nchosen {word}\n  x\nnext {word}\n"
            ),
        )?;
        commit(root, word)?;
    }
    for graph in [false, true] {
        if graph {
            git(
                root,
                &["commit-graph", "write", "--reachable", "--changed-paths"],
            )?;
        }
        for file in ["t.txt", "t.py", "t.c", "boundary.c"] {
            same(root, &["log", &format!("-L:chosen:{file}"), "HEAD"])?;
        }
    }
    Ok(())
}
