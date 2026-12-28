//! Black-box replay of the Wave 9 cli_diff_fuzz signatures on local histories.
use crate::support::{Result, fixture, git, git_command, rgit, same};
use std::{fs, path::Path};

fn history(hash: &str) -> Result<tempfile::TempDir> {
    let dir = fixture(hash)?;
    let root = dir.path();
    fs::create_dir(root.join("sub"))?;
    for i in 1..=4 {
        fs::write(root.join("sub/file"), format!("line {i}\n"))?;
        git(root, &["add", "sub/file"])?;
        git(root, &["commit", "-qm", &format!("change {i}")])?;
    }
    Ok(dir)
}

fn oid(root: &Path, name: &str) -> Result<String> {
    Ok(String::from_utf8(git(root, &["rev-parse", name])?.stdout)?
        .trim()
        .to_owned())
}

#[test]
fn all_31_corpus_clusters() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = history(hash)?;
        let root = dir.path();
        let head = oid(root, "HEAD")?;
        let older = oid(root, "HEAD~3")?;
        let range = format!("{older}..{head}");
        let back = format!("{head}..{older}");
        let zero = "0".repeat(head.len());
        // Cluster numbers follow corpus-summary.json filtered to cli_diff_fuzz.
        let cases: [&[&str]; 31] = [
            &["describe", "--always", "--abbrev=-1"],
            &["rev-parse", "--short=-1", "HEAD"],
            &["rev-list", "-n", "-1", "HEAD"],
            &["rev-list", "--skip=-10", "HEAD"],
            &["diff", "--abbrev=-2", "--skip=-1", "--skip=-1", &range],
            &["rev-list", ".."],
            &["log", "--skip=-3"],
            &["log", "--max-count=-5"],
            &["diff", "--skip=-1", "--", "-", "-"],
            &["rev-parse", "--", ".."],
            &["show", &range],
            &["show", "-1", "--", "--skip=-1"],
            &["diff", "--format=%(", "--format=%%", &range],
            &["log", "--skip=-1", "...", "-1", "..."],
            &["show", "..."],
            &["rev-parse", "--", &range, "--", "0"],
            &["log", ""],
            &["log", "..", &range],
            &["describe", "--abbrev=-2"],
            &["rev-parse", "--", "nonexistent/path", "--format=%%"],
            &["rev-parse", "--"],
            &["rev-list", "..", "..."],
            &["log", "...", ""],
            &["log", "", "..", "...", "--"],
            &["diff", "..", "--"],
            &["show", "-n", &zero, &range],
            &["rev-parse", "--", "-", "0", "--format=%("],
            &["rev-parse", "--", &zero, "", "--"],
            &["show", "--format=%(", "--format=%("],
            &["rev-parse", "--", "--bogus"],
            &["rev-parse", "--", "-1", "---", "-"],
        ];
        for (i, args) in cases.iter().enumerate() {
            eprintln!("{hash} cluster {}", i + 1);
            same(root, args)?;
        }
        for args in [
            &["log", &range, "...", "--abbrev=-2"][..],
            &["rev-list", "...", "--abbrev=-2"],
            &["log", &range, "..", ".."],
            &["diff", "--skip=-1", "--"],
            &["diff", "--skip=-1"],
            &["rev-parse", "--format=%(", ".."],
            &["rev-parse", "-", &range, ".."],
            &["show", &back],
            &["show", &range, "--format=%%"],
            &["show", &range, "-1", "--"],
            &["show", "-1", "--", "99999999999999999999", "--bogus"],
            &["diff", &back, "--format=%("],
            &["log", "--skip=-1", "--format=%("],
            &["rev-list", "--skip=-1", "..."],
            &["show", "--format=%(", "..."],
            &["rev-parse", "--", "..."],
            &["rev-parse", "--", &head],
            &["rev-parse", "--", &zero],
            &["diff", "--abbrev=-2", "--skip=-1", "--skip=-1"],
            &[
                "rev-parse",
                "--",
                "nonexistent/path",
                "--format=%%",
                "nonexistent/path",
            ],
        ] {
            same(root, args)?;
        }

        // A clean merge has no combined patch, but still emits the separator
        // after the literal template (the newline mismatch in cluster 29).
        git(root, &["checkout", "-qb", "side", "HEAD~2"])?;
        fs::write(root.join("side"), "independent\n")?;
        git(root, &["add", "side"])?;
        git(root, &["commit", "-qm", "side"])?;
        git(root, &["checkout", "-q", "main"])?;
        git(root, &["merge", "-qm", "merged", "side"])?;
        same(root, cases[28])?;
        same(root, &["show", "-1"])?;
        // A checkout reflog makes "-" resolvable by switch, but it must
        // remain an invalid revision for these read-only commands.
        for cmd in ["log", "show", "rev-list", "diff", "ls-tree", "describe"] {
            same(root, &[cmd, "-"])?;
        }
    }
    Ok(())
}

#[test]
fn empty_revisions_and_parent_paths() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = history(hash)?;
        let root = dir.path();
        for cmd in ["log", "rev-list", "diff", "show", "rev-parse"] {
            for args in [&[cmd, ""][..], &[cmd, "", "--"]] {
                let expected = git_command(root).env("LC_ALL", "C").args(args).output()?;
                let actual = rgit(root, args)?;
                assert_eq!(expected.status.code(), Some(128));
                assert_eq!(actual.status.code(), expected.status.code(), "{args:?}");
                assert_eq!(actual.stdout, expected.stdout, "{args:?}");
                assert_eq!(actual.stderr, expected.stderr, "{args:?}");
            }
            same(root, &[cmd, ".."])?;
            same(root, &[cmd, "HEAD", "--", ".."])?;
            same(&root.join("sub"), &[cmd, "HEAD", "--", ".."])?;
            same(root, &[cmd, "..."])?;
        }
        for cmd in ["log", "rev-list", "show"] {
            same(root, &[cmd, "..", "--"])?;
        }
    }
    Ok(())
}

#[test]
fn bare_symmetric_range_with_a_matching_path() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = history(hash)?;
        let root = dir.path();
        // Win32 resolves "..." to the current directory. Reproduce the
        // collision on other systems with a real, tracked path.
        #[cfg(not(windows))]
        {
            fs::write(root.join("..."), "literal\n")?;
            git(root, &["add", "--", "..."])?;
            git(root, &["commit", "-qm", "dotted path"])?;
        }
        for cmd in ["log", "show", "rev-list", "diff", "rev-parse"] {
            same(root, &[cmd, "..."])?;
            same(root, &[cmd, "...", "--"])?;
        }
        same(root, &["rev-parse", "..", "..."])?;
    }
    Ok(())
}

#[test]
fn signed_values_and_explicit_show_walks() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = history(hash)?;
        let root = dir.path();
        git(root, &["config", "core.abbrev", "11"])?;
        for cmd in ["log", "rev-list", "show", "diff"] {
            for args in [
                &[cmd, "-n", "-1", "HEAD"][..],
                &[cmd, "--max-count", "-5", "HEAD"],
                &[cmd, "--max-count=-5", "HEAD"],
                &[cmd, "--skip", "-1", "HEAD"],
                &[cmd, "--skip=-3", "HEAD"],
                &[cmd, "--abbrev=-1", "HEAD~2..HEAD"],
                &[cmd, "--abbrev", "-2", "HEAD"],
            ] {
                same(root, args)?;
            }
        }
        for args in [
            &["rev-parse", "--short", "-1", "HEAD"][..],
            &["log", "--max-count=-1", "-1", "--oneline"],
            &["log", "-1", "--max-count=-1", "--oneline"],
            &["describe", "--abbrev", "-1"],
            &["diff", "--max-count=-5", "HEAD~1", "HEAD"],
            &["rev-list", "--abbrev=-2", "--abbrev-commit", "HEAD"],
            &["log", "--abbrev=-1", "--oneline"],
            &["log", "--abbrev", "-2", "--oneline"],
            &["show", "-n", "2"],
            &["show", "--max-count=2", "--no-patch", "--format=%s"],
            &[
                "show",
                "-1",
                "--format=%s",
                "HEAD~2..HEAD",
                "--",
                "sub/file",
            ],
            &["show", "--skip=1", "--no-patch", "HEAD~3..HEAD"],
            &["show", "--max-count=0", "HEAD~2..HEAD"],
            &["show", "HEAD~2...HEAD"],
            &["show", "HEAD~2.."],
            &["show", "--no-patch", "HEAD~2", "HEAD"],
            &["diff", "--abbrev=-2", "HEAD~2", "HEAD"],
            &["diff", "--format=%%", "HEAD~2", "HEAD"],
        ] {
            same(root, args)?;
        }
    }
    Ok(())
}

#[test]
fn separator_order_and_masks() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = history(hash)?;
        let root = dir.path();
        for mask in [
            "--no-revs",
            "--no-flags",
            "--revs-only",
            "--flags",
            "--sq",
            "--sq-quote",
        ] {
            same(
                root,
                &["rev-parse", mask, "HEAD", "--", "HEAD", "--bogus", "", "--"],
            )?;
        }
        for args in [
            &["rev-parse", "--", "--", "HEAD", "--show-toplevel"][..],
            &["rev-parse", "HEAD~1..HEAD", "--", "HEAD~1..HEAD"],
            &["rev-parse", "..", "..."],
            &["rev-parse", "..", "--bogus"],
            &["rev-parse", "..", "HEAD~1..HEAD"],
            &[
                "rev-parse",
                "--no-flags",
                "--no-revs",
                "HEAD",
                "--",
                "--bogus",
            ],
            &["rev-parse", "--prefix", "sub/", "--", ".."],
            &["rev-parse", "--verify", "HEAD", "--", "other"],
            &["rev-parse", "--sq-quote", "--", "a'b", "!"],
        ] {
            same(root, args)?;
        }
    }
    Ok(())
}

#[test]
fn show_filters_before_count_and_skips_only_distinct_commits() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = history(hash)?;
        let root = dir.path();
        for args in [
            &["show", "-1", "--diff-filter=A", "HEAD"][..],
            &["show", "-1", "--diff-filter=A", "-s", "--format=%s", "HEAD"],
            &["show", "--skip=1", "HEAD:sub/file"],
            &["show", "--skip=1", "nonexistent"],
            &["show", "--skip=1", "-s", "--format=%s", "v1", "HEAD"],
            &[
                "show",
                "--skip=1",
                "-s",
                "--format=%s",
                "HEAD",
                "HEAD",
                "HEAD~1",
            ],
            &["show", "-2", "-s", "--format=%S", "main"],
            &["show", "-s", "--format=%S", "HEAD~2..main"],
        ] {
            same(root, args)?;
        }
    }
    Ok(())
}

#[test]
fn show_range_retains_hunk_headings_outside_context() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = fixture(hash)?;
        let root = dir.path();
        let mut text = String::from("heading\none\ntwo\nthree\n");
        for i in 1..=3 {
            text.push_str(&format!("content {i}\n"));
            fs::write(root.join("file"), &text)?;
            git(root, &["add", "file"])?;
            git(root, &["commit", "-qm", &format!("append {i}")])?;
        }
        same(root, &["show", "HEAD~2..HEAD"])?;
        same(root, &["show", "-2"])?;
        same(root, &["log", "-p", "HEAD~2..HEAD"])?;
    }
    Ok(())
}

#[test]
fn counted_merge_shows_first_parent_stats_and_combined_names() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = history(hash)?;
        let root = dir.path();
        git(root, &["switch", "-qc", "side", "HEAD~2"])?;
        fs::write(root.join("side"), "only on side\n")?;
        git(root, &["add", "side"])?;
        git(root, &["commit", "-qm", "side"])?;
        git(root, &["switch", "-q", "main"])?;
        git(root, &["merge", "--no-commit", "side"])?;
        fs::write(root.join("sub/file"), "manual resolution\n")?;
        git(root, &["commit", "-qam", "merge"])?;
        for flag in ["--stat", "--name-only", "--name-status"] {
            same(root, &["show", "-1", flag])?;
            same(root, &["show", flag])?;
        }
        same(root, &["diff", "-1", "HEAD^!"])?;
        same(root, &["diff", "-1", "HEAD^!", "sub/file"])?;
    }
    Ok(())
}

#[test]
fn show_ranges_share_pack_catalogs() -> Result {
    use crate::w50_read_hotspot_audit::{import, init};
    use rgit_core::store::{hotpath_counters, reset_hotpath_counters};
    use std::io::Write;
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        let mut stream = Vec::new();
        for i in 1..=33 {
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{i}\ncommitter A <a@a> {} +0000\ndata 1\nx\n",
                1700000000 + i
            )?;
        }
        import(root, &stream)?;
        git(root, &["repack", "-ad"])?;
        for n in [4, 16, 32] {
            reset_hotpath_counters();
            same(
                root,
                &["show", "-s", "--format=%H", &format!("main~{n}..main")],
            )?;
            let work = hotpath_counters();
            eprintln!("range={n} catalogs={}", work.pack_catalog_opens);
            assert!((1..=10).contains(&work.pack_catalog_opens), "{n} {work:?}");
        }
    }
    Ok(())
}

#[test]
fn implicit_paths_are_normalized_and_checked_before_output() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = history(hash)?;
        let root = dir.path();
        fs::write(root.join("sub/file"), "dirty\n")?;
        for args in [
            &["rev-parse", "sub/file", "sub/"][..],
            &["show", "sub/file", "nonexistent"],
            &["show", "--", "sub/file", "nonexistent"],
            &["diff", "-1", "sub/file"],
            &["diff", "-1", "HEAD"],
            &["rev-list", "--count", "."],
            &["rev-list", "--count", "--all", "."],
        ] {
            same(root, args)?;
        }
        for args in [
            &["rev-parse", "file", "../file.txt"][..],
            &["diff", "..", "nonexistent"],
            &["diff", "--", "..", "nonexistent"],
            &["show", "file", "nonexistent"],
        ] {
            same(&root.join("sub"), args)?;
        }
    }
    Ok(())
}

#[test]
fn every_pretty_format_is_validated_before_overriding() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = history(hash)?;
        for cmd in ["log", "show", "rev-list", "diff"] {
            same(dir.path(), &[cmd, "--format=bogus", "--format=%s", "HEAD"])?;
            same(dir.path(), &[cmd, "--pretty=%H", "--format=%s", "HEAD"])?;
        }
    }
    Ok(())
}
