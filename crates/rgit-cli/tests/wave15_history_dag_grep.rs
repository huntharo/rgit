use crate::support::{Result, git, same};
use crate::w50_read_hotspot_audit::init;

#[test]
fn reflog_dates_select_identity_time_and_keep_ordinal_start() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    for message in ["one", "two"] {
        git(root, &["commit", "--allow-empty", "-qm", message])?;
    }
    for fmt in [
        "raw",
        "unix",
        "iso",
        "iso-strict",
        "rfc",
        "short",
        "format:%Y%m%d",
    ] {
        same(root, &["reflog", "show", &format!("--date={fmt}"), "HEAD"])?;
        for selector in ["HEAD", "HEAD@{1}"] {
            same(
                root,
                &["reflog", "--date", fmt, "--format=%gD %gd %gs", selector],
            )?;
        }
    }
    same(root, &["reflog", "HEAD"])
}

#[test]
fn extended_punctuation_and_large_counted_alternatives() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    let pattern = r#"(A3T[A-Z0-9]|AKIA|AGPA|AIDA|AROA|AIPA|ANPA|ANVA|ASIA)[A-Z0-9]{16}|("|')?(AWS|aws|Aws)?_?(SECRET|secret|Secret)?_?(ACCESS|access|Access)?_?(KEY|key|Key)("|')?\s*(:|=>|=)\s*("|')?[A-Za-z0-9/\+=]{40}("|')?|("|')?(AWS|aws|Aws)?_?(ACCOUNT|account|Account)_?(ID|id|Id)?("|')?\s*(:|=>|=)\s*("|')?[0-9]{4}\-?[0-9]{4}\-?[0-9]{4}("|')?"#;
    let data = format!(
        "AWS_SECRET_ACCESS_KEY = '{}'\naccount_id: 0123-1234-2345\naccount = 123456789012\naccount_id = 123\nAKIA0123456789ABCDEF\n",
        "+/=".repeat(13) + "+"
    );
    std::fs::write(root.join("sample"), data)?;
    git(root, &["add", "sample"])?;
    git(root, &["commit", "-qm", "sample"])?;
    let portable = pattern.replace(r"\s", "[[:space:]]");
    for expr in [portable.as_str(), r"[\+]", r"\-", r"[\+=]{2}"] {
        same(root, &["grep", "-E", expr, "HEAD"])?;
    }
    if cfg!(target_os = "macos") {
        for expr in [pattern, r"\s", r"\S", r"\w", r"\W", r"\d", r"\D"] {
            let result = crate::support::rgit(root, &["grep", "-E", expr, "HEAD"])?;
            assert_eq!(result.status.code(), Some(128), "{expr}: {result:?}");
            assert!(result.stdout.is_empty(), "{expr}: {result:?}");
        }
    } else {
        same(root, &["grep", "-E", pattern, "HEAD"])?;
    }
    Ok(())
}

fn measured(root: &std::path::Path, args: &[&str]) -> Result<rgit_core::store::HotpathCounters> {
    let expected = git(root, args)?;
    rgit_core::store::reset_hotpath_counters();
    let actual = crate::support::rgit(root, args)?;
    let work = rgit_core::store::hotpath_counters();
    assert!(
        actual.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    Ok(work)
}

#[test]
fn release_queries_bound_object_reads_at_three_scales() -> Result {
    use std::io::Write;
    for n in [16, 32, 64] {
        let dir = init("sha1")?;
        let root = dir.path();
        let mut stream = Vec::new();
        for i in 1..=n {
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{i}\ncommitter A <a@a> {} +0000\ndata 1\nx",
                1700000000 + i
            )?;
            writeln!(stream, "M 100644 inline files/f{i}\ndata 9\nhit hit\nx\n")?;
            if i < n {
                writeln!(
                    stream,
                    "tag v{i}\nfrom :{i}\ntagger A <a@a> {} +0000\ndata 1\nx",
                    1700000000 + i
                )?;
            }
        }
        let ids = crate::w50_read_hotspot_audit::import(root, &stream)?;
        git(root, &["pack-refs", "--all"])?;
        git(root, &["repack", "-adq"])?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;
        let tags = String::from_utf8(
            git(
                root,
                &["for-each-ref", "--format=%(objectname)", "refs/tags/"],
            )?
            .stdout,
        )?;
        let mut args = vec!["merge-base", "--independent"];
        args.extend(tags.lines().chain(tags.lines()));
        let w = measured(root, &args)?;
        assert!(
            (1..=n).contains(&w.graph_visited_nodes)
                && w.odb_commit_reads <= 2
                && w.pack_record_reads <= 2 * n,
            "{n} {w:?}"
        );
        let w = measured(root, &["describe", "--match=v*", "--always", "HEAD"])?;
        assert!(
            w.odb_commit_reads <= 5 && w.pack_record_reads <= 10,
            "{n} {w:?}"
        );
        for flag in ["", "--all"] {
            let mut args = vec!["merge-base"];
            if !flag.is_empty() {
                args.push(flag);
            }
            args.extend([ids[n - 1].as_str(), ids[n - 4].as_str()]);
            let w = measured(root, &args)?;
            assert!(
                (1..=4).contains(&w.graph_visited_nodes) && w.odb_commit_reads <= 4,
                "{n} {w:?}"
            );
        }
        let w = measured(root, &["rev-list", "--topo-order", "-4", "HEAD"])?;
        assert!(
            (4..=6).contains(&w.graph_visited_nodes) && w.odb_commit_reads <= 3,
            "{n} {w:?}"
        );
        let w = measured(root, &["rev-list", "--count", &format!("v{}..HEAD", n - 4)])?;
        assert!(
            (4..=6).contains(&w.graph_visited_nodes) && w.odb_commit_reads <= 3,
            "{n} {w:?}"
        );
        let w = measured(root, &["rev-list", "--objects", "-n", "4", "HEAD"])?;
        assert!(
            w.rev_list_tree_reads == 8 && w.rev_list_blob_reads == 0,
            "{n} {w:?}"
        );
        let w = measured(
            root,
            &["rev-list", "--bisect", &format!("HEAD~{}..HEAD", n - 1)],
        )?;
        assert!(
            w.graph_visited_nodes <= 2 * n && w.odb_commit_reads <= 5,
            "{n} {w:?}"
        );
        let w = measured(root, &["grep", "-F", "-c", "hit", "HEAD", "--", "files"])?;
        assert_eq!(w.grep_paths, n);
        assert!(w.odb_blob_reads <= n && w.odb_tree_reads <= 5, "{n} {w:?}");
    }
    Ok(())
}

#[test]
fn unchanged_merge_paths_do_not_expand_sibling_directories() -> Result {
    use std::io::Write;
    for n in [16, 32, 64] {
        let dir = init("sha1")?;
        let root = dir.path();
        let file = "int chosen(void)\n{\n  return 0;\n}\n";
        let mut stream = Vec::new();
        writeln!(
            stream,
            "commit refs/heads/main\nmark :1\ncommitter A <a@a> 1700000000 +0000\ndata 1\nx\nM 100644 inline init/main.c\ndata {}\n{file}\n",
            file.len()
        )?;
        for i in 1..=n {
            let side = 2 * i;
            writeln!(
                stream,
                "commit refs/heads/topic{i}\nmark :{side}\ncommitter A <a@a> {} +0000\ndata 1\nx\nfrom :{}",
                1700000000 + side,
                side - 1
            )?;
            for j in 0..n {
                writeln!(
                    stream,
                    "M 100644 inline dir{i}/nest{j}/file\ndata 4\n{i:04}"
                )?;
            }
            writeln!(
                stream,
                "\ncommit refs/heads/main\nmark :{}\ncommitter A <a@a> {} +0000\ndata 1\nm\nmerge :{side}",
                side + 1,
                1700000001 + side
            )?;
            for j in 0..n {
                writeln!(
                    stream,
                    "M 100644 inline dir{i}/nest{j}/file\ndata 4\n{i:04}"
                )?;
            }
            writeln!(stream, "M 100644 inline extra\ndata 4\n{i:04}\n")?;
        }
        crate::w50_read_hotspot_audit::import(root, &stream)?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;
        for range in ["-L:chosen:init/main.c", "-L1,4:init/main.c"] {
            let w = measured(root, &["log", range, "-n", "1", "--no-patch"])?;
            assert_eq!(w.graph_visited_nodes, n + 1);
            assert!(
                w.odb_tree_reads <= 10 && w.odb_commit_reads <= 5,
                "{n} {w:?}"
            );
        }
        let w = measured(
            root,
            &[
                "log",
                "--raw",
                "--no-abbrev",
                "--no-renames",
                "-c",
                "--merges",
                "-n",
                "4",
                "HEAD",
            ],
        )?;
        assert!(w.odb_tree_reads <= 12, "{n} {w:?}");
        if n == 64 {
            git(root, &["repack", "-adq"])?;
            same(
                root,
                &[
                    "log",
                    "--raw",
                    "--no-abbrev",
                    "--no-renames",
                    "-c",
                    "--merges",
                    "HEAD",
                ],
            )?;
        }
    }
    Ok(())
}

/// Both parents explain part of the selected function. The second lane
/// must reach the common base before projecting the united claim there.
#[test]
fn split_line_claims_rejoin_before_the_cold_tail() -> Result {
    use std::io::Write;
    for n in [16, 32, 64] {
        let dir = init("sha256")?;
        let root = dir.path();
        let mut stream = Vec::new();
        for i in 1..=n {
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{i}\ncommitter A <a@a> {} +0000\ndata 1\nx\n",
                1700000000 + i
            )?;
        }
        for (branch, left, right, parents) in [
            ("main", 0, 0, vec![n]),
            ("main", 1, 0, vec![n + 1]),
            ("side", 0, 2, vec![n + 1]),
            ("main", 1, 2, vec![n + 2, n + 3]),
        ] {
            let mark = n + 1 + left + right;
            let file = format!(
                "int chosen(void)\n{{\n    int a = {left};\n    int b = {right};\n    return a+b;\n}}\n"
            );
            writeln!(
                stream,
                "commit refs/heads/{branch}\nmark :{mark}\ncommitter A <a@a> {} +0000\ndata 1\nx",
                1700000000 + mark
            )?;
            for (j, parent) in parents.iter().enumerate() {
                let edge = if j == 0 { "from" } else { "merge" };
                writeln!(stream, "{edge} :{parent}")?;
            }
            writeln!(stream, "M 100644 inline f.c\ndata {}\n{file}\n", file.len())?;
        }
        crate::w50_read_hotspot_audit::import(root, &stream)?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;
        for range in ["-L:chosen:f.c", "-L1,6:f.c"] {
            let w = measured(root, &["log", range, "-n", "4", "--no-patch"])?;
            assert_eq!(w.graph_visited_nodes, 4, "{n} {w:?}");
            assert!(w.odb_commit_reads <= 6, "{n} {w:?}");
        }
    }
    Ok(())
}

#[test]
fn unselected_parent_edges_still_order_split_line_claims() -> Result {
    use std::io::Write;
    let dir = init("sha1")?;
    let root = dir.path();
    let mut stream = Vec::new();
    // Merge 3 restores 1's tree, dropping 2 from the first line of
    // descent. Merge 5 selects lines from both 4 and 2. Although 3
    // sends no lines to 2, commit 4 must still precede its ancestor 2.
    for (mark, parents, a, b) in [
        (1, "", 0, 0),
        (2, "from :1\n", 1, 0),
        (3, "from :2\nmerge :1\n", 0, 0),
        (4, "from :3\n", 0, 2),
        (5, "from :4\nmerge :2\n", 1, 2),
    ] {
        let file = format!("int foo(void)\n{{\n int a = {a};\n int b = {b};\n return a+b;\n}}\n");
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{mark}\ncommitter A <a@a> {} +0000\ndata 1\n{mark}\n{parents}M 100644 inline f.c\ndata {}\n{file}\n",
            1700000000 + mark,
            file.len()
        )?;
    }
    crate::w50_read_hotspot_audit::import(root, &stream)?;
    git(
        root,
        &["commit-graph", "write", "--reachable", "--changed-paths"],
    )?;
    same(
        root,
        &["log", "-L:foo:f.c", "--format=%s", "--no-patch", "-n", "5"],
    )
}
