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
        same(root, &["log", "--numstat", "--dirstat"])?;
        same(root, &["rev-list", "--ignore-missing", ":/first"])?;
        same(root, &["rev-list", "--ignore-missing", "HEAD@{1}..HEAD"])?;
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
        same(root, &["log", "--raw", "-m", "--merges"])?;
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

#[test]
fn log_modes_bound_packed_reads_per_change() -> Result {
    use crate::support::rgit;
    use rgit_core::store::{hotpath_counters, reset_hotpath_counters};

    let dir = init("sha1")?;
    let root = dir.path();
    for i in 1..=32 {
        fs::write(
            root.join("file.c"),
            format!("int chosen(void)\n{{\n    return {i};\n}}\n"),
        )?;
        commit(root, "edit")?;
        if ![8, 16, 32].contains(&i) {
            continue;
        }
        git(root, &["repack", "-adq", "--window=0"])?;
        git(root, &["prune-packed"])?;
        for args in [
            &["log", "--numstat"][..],
            &["log", "--raw", "--no-abbrev", "--no-renames", "-c"],
            &["log", "--ignore-missing", "absent..HEAD", "HEAD"],
            &["log", "-L:chosen:file.c", "--no-patch"],
        ] {
            let expected = git(root, args)?;
            reset_hotpath_counters();
            let actual = rgit(root, args)?;
            let work = hotpath_counters();
            assert_eq!(actual.stdout, expected.stdout, "{args:?} n={i}");
            assert!(
                (i..=12 * i).contains(&work.pack_record_reads),
                "{args:?} n={i} {work:?}"
            );
        }
    }
    Ok(())
}

// A fresh process must not inherit a negative Bloom answer after graph damage.
#[test]
fn bloom_history_reopens_after_graph_damage() -> Result {
    use crate::support::rgit_subprocess;
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        fs::write(root.join("first"), "one\n")?;
        commit(root, "seed")?;
        git(root, &["mv", "first", "final"])?;
        commit(root, "move")?;
        fs::write(root.join("unrelated"), "other\n")?;
        commit(root, "noise")?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;
        let path = root.join(".git/objects/info/commit-graph");
        let bytes = fs::read(&path)?;
        let topo = ["rev-list", "--topo-order", "-2", "HEAD", "--", "final"];
        let follow = ["log", "--stat", "--follow", "--", "final"];
        let expected = git(root, &topo)?.stdout;
        let expected_follow = git(root, &follow)?.stdout;
        same(root, &follow)?;
        fs::remove_file(&path)?;
        fs::write(&path, &bytes[..4])?;
        let list = rgit_subprocess(root, &topo)?;
        assert!(list.status.success(), "{list:?}");
        assert_eq!(list.stdout, expected);
        assert!(String::from_utf8_lossy(&list.stderr).contains("commit-graph"));
        let log = rgit_subprocess(root, &follow)?;
        assert!(log.status.success(), "{log:?}");
        assert_eq!(log.stdout, expected_follow);
        fs::write(&path, bytes)?;
        same(root, &topo)?;
        same(root, &follow)?;
    }
    Ok(())
}

#[test]
fn combined_raw_shares_pack_catalog_across_merges() -> Result {
    use crate::support::{git_command, rgit};
    use rgit_core::store::{hotpath_counters, reset_hotpath_counters};
    use std::io::Write;
    use std::process::Stdio;

    for n in [8, 16, 32] {
        let dir = init("sha1")?;
        let root = dir.path();
        let mut child = git_command(root)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .spawn()?;
        let mut input = child.stdin.take().ok_or("stdin")?;
        for i in 0..=2 * n {
            let branch = if i % 2 == 0 { "main" } else { "side" };
            writeln!(
                input,
                "commit refs/heads/{branch}\nmark :{}\ncommitter A <a@a> {} +0000\ndata 1\nx",
                i + 1,
                1700000000 + i
            )?;
            if i % 2 == 1 {
                writeln!(input, "from :{i}")?;
            } else if i > 0 {
                writeln!(input, "from :{}\nmerge :{i}", i - 1)?;
            }
            writeln!(input, "M 100644 inline f\ndata 4\n{i:04}\n")?;
        }
        drop(input);
        assert!(child.wait()?.success());
        git(root, &["repack", "-adqf", "--window=0"])?;
        let args = [
            "log",
            "--raw",
            "-c",
            "--merges",
            "--no-renames",
            "--no-abbrev",
        ];
        let expected = git(root, &args)?;
        reset_hotpath_counters();
        let actual = rgit(root, &args)?;
        let work = hotpath_counters();
        assert_eq!(actual.stdout, expected.stdout);
        assert_eq!(
            actual
                .stdout
                .split(|&b| b == b'\n')
                .filter(|l| l.starts_with(b"::"))
                .count(),
            n
        );
        assert!(
            (1..=12).contains(&work.pack_catalog_opens),
            "n={n} {work:?}"
        );
        assert!(work.pack_record_reads <= 12 * n, "n={n} {work:?}");
    }
    Ok(())
}
