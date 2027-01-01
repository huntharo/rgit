//! Wave 23 Lane 3 deterministic work-count, scaling, and dual-hash Git parity
//! tests covering:
//! - `W23-H`: `blame -w -C -C` zero-interning parallel copy detection and
//!   `has_viable_run` copy-tree skip + persistent tree batch pool.
//! - `W23-J`: `diff --dirstat=files,0` zero-blob-read fast path and parallel
//!   tree-to-tree diff.
//! - `W23-K`: exact CSR WAND 4-slot rename tie-breaking, crowding, and `R050`
//!   threshold parity past 1,024 sources.

use std::{fs, path::Path, process::Command};

use rgit_core::{
    BStr, DiffRequest, DiffSource, Repository, SimilarityOptions,
    blame::{BlameOptions, DEFAULT_COPY_SCORE},
    diff_options::{ContentDiff, DiffFilter},
    log_show::{DirstatMode, HistoryDiff},
    store::{hotpath_counters, reset_hotpath_counters},
};

use crate::common::Result;

fn git_in(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut cmd = Command::new("git");
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }
    let out = cmd
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join(".missing-global-config"))
        .env("GIT_AUTHOR_NAME", "Wave23 Test")
        .env("GIT_AUTHOR_EMAIL", "wave23@example.invalid")
        .env("GIT_COMMITTER_NAME", "Wave23 Test")
        .env("GIT_COMMITTER_EMAIL", "wave23@example.invalid")
        .env("GIT_AUTHOR_DATE", "1767300000 +0000")
        .env("GIT_COMMITTER_DATE", "1767300000 +0000")
        .args(["-c", "gc.auto=0"])
        .args(args)
        .output()?;
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn init_repo(root: &Path, hash: &str) -> Result {
    git_in(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
    Ok(())
}

/// Parse `(commit_hex, orig_line, filename)` per final line from
/// `git blame --line-porcelain`.
fn parse_git_line_porcelain(raw: &[u8]) -> Vec<(String, usize, String)> {
    let text = String::from_utf8_lossy(raw);
    let mut out = Vec::new();
    let mut cur_oid = String::new();
    let mut cur_orig = 0usize;
    let mut cur_file = String::new();
    for line in text.lines() {
        if line.starts_with('\t') {
            out.push((cur_oid.clone(), cur_orig, cur_file.clone()));
        } else if let Some(rest) = line.strip_prefix("filename ") {
            cur_file = rest.to_string();
        } else if cur_oid.is_empty()
            || (line.len() >= 40
                && line.as_bytes()[0].is_ascii_hexdigit()
                && line.split_whitespace().count() >= 3
                && line.split_whitespace().next().is_some_and(|tok| {
                    (tok.len() == 40 || tok.len() == 64)
                        && tok.bytes().all(|b| b.is_ascii_hexdigit())
                }))
        {
            let mut parts = line.split_whitespace();
            cur_oid = parts.next().unwrap_or_default().to_string();
            cur_orig = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        }
    }
    out
}

#[test]
fn blame_copy_w_cc_parity_and_linear_scaling_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut read_counts = Vec::new();
        for n in [16usize, 32, 64] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            init_repo(root, hash)?;

            // Commit 1: source file with copied block + n unrelated sibling files.
            let copied_block = (0..12)
                .map(|i| format!("    int copied_computation_{i:02} = value * {i} + 13;\n"))
                .collect::<String>();
            fs::write(
                root.join("donor.c"),
                format!(
                    "int donor_head(void) {{ return 0; }}\n{copied_block}int donor_tail(void) {{ return 1; }}\n"
                ),
            )?;
            for i in 0..n {
                fs::write(
                    root.join(format!("sib_{i:03}.c")),
                    format!("// sibling {i}\nint sib_fn_{i}(int x) {{\n    return x + {i};\n}}\n"),
                )?;
            }
            git_in(root, &["add", "."])?;
            git_in(root, &["commit", "-qm", "base"])?;

            // Commit 2: create target.c with a whitespace-modified copy from
            // unmodified donor.c alongside n sibling files so `-C -C` scans the
            // full parent tree and attributes the block to donor.c.
            let ws_modified_block = (0..12)
                .map(|i| format!("\t\tint   copied_computation_{i:02}  =  value * {i} + 13;\n"))
                .collect::<String>();
            fs::write(
                root.join("target.c"),
                format!("int target_init(void) {{ return 0; }}\n{ws_modified_block}"),
            )?;
            for i in 0..n {
                fs::write(
                    root.join(format!("sib_{i:03}.c")),
                    format!(
                        "// sibling {i} updated\nint sib_fn_{i}(int x) {{\n    return x + {i} + 1;\n}}\n"
                    ),
                )?;
            }
            git_in(root, &["add", "."])?;
            git_in(root, &["commit", "-qm", "copy with ws and sibling churn"])?;
            git_in(root, &["repack", "-adq"])?;
            git_in(
                root,
                &["commit-graph", "write", "--reachable", "--changed-paths"],
            )?;

            let git_out = git_in(
                root,
                &[
                    "blame",
                    "--line-porcelain",
                    "-w",
                    "-C",
                    "-C",
                    "HEAD",
                    "--",
                    "target.c",
                ],
            )?;
            let expected = parse_git_line_porcelain(&git_out);

            let repo = Repository::discover(root)?;
            reset_hotpath_counters();
            let blame = repo.blame_with_options(
                Some(BStr::new(b"HEAD")),
                b"target.c",
                &BlameOptions {
                    ignore_whitespace: true,
                    copies: Some((2, DEFAULT_COPY_SCORE)),
                    ..Default::default()
                },
            )?;
            let counts = hotpath_counters();
            read_counts.push(counts.object_reads);

            let actual: Vec<(String, usize, String)> = blame
                .lines
                .iter()
                .map(|line| {
                    let origin = &blame.origins[line.origin];
                    (
                        origin.id.to_string(),
                        line.original,
                        String::from_utf8_lossy(&origin.path).into_owned(),
                    )
                })
                .collect();
            assert_eq!(
                actual, expected,
                "{hash} n={n}: blame -w -C -C must match C Git line-for-line"
            );
            assert!(
                actual.iter().any(|(_, _, p)| p == "donor.c"),
                "{hash} n={n}: copied whitespace-modified lines must attribute to donor.c"
            );
        }
        // Linear O(n) scaling across n=16, 32, 64: 4n reads must stay well below quadratic.
        assert!(
            read_counts[2] <= read_counts[0] * 5 + 32,
            "{hash}: blame -w -C -C object_reads scaled super-linearly: {read_counts:?}"
        );
    }
    Ok(())
}

#[test]
fn blame_short_edit_skips_copy_source_tree_walks_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        init_repo(root, hash)?;

        fs::write(root.join("target.c"), "line_a\nline_b\n")?;
        for d in 0..24 {
            let sub = root.join(format!("pkg_{d:02}/sub"));
            fs::create_dir_all(&sub)?;
            fs::write(
                sub.join("mod.c"),
                format!("int f_{d}(void) {{ return {d}; }}\n"),
            )?;
        }
        git_in(root, &["add", "."])?;
        git_in(root, &["commit", "-qm", "base"])?;

        // Commit 2: tiny 3-byte edit to target.c (< 40 alnum copy threshold)
        // alongside edits across all 24 deep subdirectories.
        fs::write(root.join("target.c"), "line_a\nxy\nline_b\n")?;
        for d in 0..24 {
            fs::write(
                root.join(format!("pkg_{d:02}/sub/mod.c")),
                format!("int f_{d}(void) {{ return {d} + 1; }}\n"),
            )?;
        }
        git_in(root, &["commit", "-qam", "short edit + unrelated subdirs"])?;
        git_in(root, &["repack", "-adq"])?;

        let repo = Repository::discover(root)?;
        reset_hotpath_counters();
        let plain = repo.blame_with_options(
            Some(BStr::new(b"HEAD")),
            b"target.c",
            &BlameOptions::default(),
        )?;
        let plain_counts = hotpath_counters();

        reset_hotpath_counters();
        let with_cc = repo.blame_with_options(
            Some(BStr::new(b"HEAD")),
            b"target.c",
            &BlameOptions {
                copies: Some((2, DEFAULT_COPY_SCORE)),
                ..Default::default()
            },
        )?;
        let cc_counts = hotpath_counters();

        assert_eq!(plain.lines.len(), with_cc.lines.len());
        assert_eq!(
            cc_counts.odb_tree_reads, plain_counts.odb_tree_reads,
            "{hash}: short edit (< copy threshold) must skip copy_sources tree walks (plain={plain_counts:?}, cc={cc_counts:?})"
        );
    }
    Ok(())
}

fn base_diff_request<'a>(filter: &'a DiffFilter) -> DiffRequest<'a> {
    DiffRequest {
        relative: b"",
        pickaxe: Default::default(),
        style: HistoryDiff::None,
        renames: None,
        similarity: SimilarityOptions::default(),
        content: ContentDiff::default(),
        order: Default::default(),
        filter,
        dirstat_changes: false,
        raw: false,
        check: false,
        submodule: Default::default(),
        ignore_submodules: None,
        whitespace: None,
        combined: Default::default(),
    }
}

#[test]
fn dirstat_files_skips_blob_reads_and_scales_linearly_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut tree_reads = Vec::new();
        for n in [32usize, 64, 128] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            init_repo(root, hash)?;

            for i in 0..n {
                let d = root.join(format!("d{:02}", i % 16));
                fs::create_dir_all(&d)?;
                fs::write(
                    d.join(format!("f_{i:03}.txt")),
                    format!("base content for file {i}\n").repeat(20),
                )?;
            }
            fs::write(root.join("chmod_only.sh"), "#!/bin/sh\necho hi\n")?;
            git_in(root, &["add", "."])?;
            git_in(root, &["commit", "-qm", "base"])?;

            for i in 0..n {
                let d = root.join(format!("d{:02}", i % 16));
                fs::write(
                    d.join(format!("f_{i:03}.txt")),
                    format!("changed content for file {i}\n").repeat(20),
                )?;
            }
            git_in(root, &["update-index", "--chmod=+x", "chmod_only.sh"])?;
            git_in(root, &["add", "."])?;
            git_in(root, &["commit", "-qm", "modify all"])?;
            git_in(root, &["repack", "-adq"])?;

            let repo = Repository::discover(root)?;
            let filter = DiffFilter::default();
            let request = DiffRequest {
                style: HistoryDiff::Dirstat {
                    mode: DirstatMode::Files,
                    stat: false,
                    patch: false,
                },
                renames: Some(50),
                dirstat_changes: true,
                ..base_diff_request(&filter)
            };
            reset_hotpath_counters();
            let report = repo.diff_report(
                DiffSource::Trees(BStr::new(b"HEAD~1"), BStr::new(b"HEAD")),
                &[],
                &request,
            )?;
            let counts = hotpath_counters();
            tree_reads.push(counts.odb_tree_reads);

            // Pure mode change does not count toward --dirstat=files; all n modified files do.
            assert_eq!(
                report.damage.len(),
                n,
                "{hash} n={n}: expected exactly {n} changed-content files in damage"
            );
            // Zero blob reads! Every object read must be a commit or tree, never the 2*n modified blobs.
            assert!(
                counts.object_reads <= counts.odb_tree_reads + 6,
                "{hash} n={n}: --dirstat=files must not inflate modified blobs (object_reads={}, tree_reads={})",
                counts.object_reads,
                counts.odb_tree_reads
            );
        }
        assert!(
            tree_reads[2] <= tree_reads[0] * 2 + 8,
            "{hash}: tree reads across 16 directories should stay bounded: {tree_reads:?}"
        );
    }
    Ok(())
}

#[test]
fn parallel_tree_diff_handles_type_changes_and_dir_collisions_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        init_repo(root, hash)?;

        // 20 top-level dirs to trigger multi-lane parallel_tree_diff.
        for i in 0..20 {
            let sub = root.join(format!("mod_{i:02}/inner"));
            fs::create_dir_all(&sub)?;
            fs::write(sub.join("keep.txt"), format!("keep {i}\n"))?;
            fs::write(sub.join("mod.txt"), format!("old {i}\n"))?;
            fs::write(sub.join("del.txt"), format!("del {i}\n"))?;
        }
        fs::write(root.join("collide"), "file becomes dir\n")?;
        fs::create_dir_all(root.join("dir_to_file"))?;
        fs::write(root.join("dir_to_file/leaf.txt"), "leaf\n")?;
        git_in(root, &["add", "."])?;
        git_in(root, &["commit", "-qm", "base"])?;

        for i in 0..20 {
            let sub = root.join(format!("mod_{i:02}/inner"));
            fs::write(sub.join("mod.txt"), format!("new {i}\n"))?;
            fs::remove_file(sub.join("del.txt"))?;
            fs::write(sub.join("add.txt"), format!("add {i}\n"))?;
        }
        fs::remove_file(root.join("collide"))?;
        fs::create_dir_all(root.join("collide"))?;
        fs::write(root.join("collide/inside.txt"), "now inside dir\n")?;
        fs::remove_dir_all(root.join("dir_to_file"))?;
        fs::write(root.join("dir_to_file"), "dir becomes file\n")?;
        git_in(root, &["add", "-A"])?;
        git_in(root, &["commit", "-qm", "churn"])?;

        let git_raw = git_in(
            root,
            &["diff", "--no-renames", "--name-status", "HEAD~1", "HEAD"],
        )?;
        let expected: Vec<(u8, Vec<u8>)> = git_raw
            .split(|&b| b == b'\n')
            .filter(|l| !l.is_empty())
            .map(|l| -> Result<(u8, Vec<u8>)> {
                let tab = l
                    .iter()
                    .position(|&b| b == b'\t')
                    .ok_or("name-status line missing tab")?;
                Ok((l[0], l[tab + 1..].to_vec()))
            })
            .collect::<Result<Vec<_>>>()?;

        let repo = Repository::discover(root)?;
        let filter = DiffFilter::default();
        let report = repo.diff_report(
            DiffSource::Trees(BStr::new(b"HEAD~1"), BStr::new(b"HEAD")),
            &[],
            &base_diff_request(&filter),
        )?;
        let actual: Vec<(u8, Vec<u8>)> = report
            .entries
            .iter()
            .map(|e| (e.code, e.path.clone()))
            .collect();
        assert_eq!(
            actual, expected,
            "{hash}: parallel_tree_diff must match C Git exactly"
        );
    }
    Ok(())
}

#[test]
fn rename_crowded_4slots_r050_and_over_1024_ties_match_git_dual_hash() -> Result {
    use std::io::Write as _;
    use std::process::Stdio;

    let run_fi = |root: &Path, stream: &[u8]| -> Result {
        let mut child = crate::common::git_command(root)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .spawn()?;
        child.stdin.take().ok_or("stdin")?.write_all(stream)?;
        let status = child.wait()?;
        assert!(status.success(), "fast-import failed: {status}");
        Ok(())
    };

    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        init_repo(root, hash)?;

        // >1,024 deleted sources sharing a common boilerplate prefix plus a
        // controlled R050 boundary pair against `old_1035.h` (past 1,024) and
        // 6 AMD-style almost-identical headers crowding the 4 candidate slots.
        let header: String = (0..10)
            .map(|i| format!("/* shared header line {i:02} */\n"))
            .collect();
        let amd_shared: String = (0..32)
            .map(|i| format!("/* amd header shared line {i:02} */\n"))
            .collect();

        let mut stream = Vec::new();
        writeln!(
            stream,
            "commit refs/heads/main\nmark :1\ncommitter A <a@b.test> 1700000000 +0000\ndata 4\nbase"
        )?;
        for i in 0..1040usize {
            let body: String = if i == 1035 {
                // Exact 50% similarity with `new_r50.h`: 10 shared header lines
                // (300 bytes) + 10 unique lines of identical length (300 bytes).
                (0..10)
                    .map(|j| format!("/* unique old_1035_l{j:02}__ */\n"))
                    .collect()
            } else {
                // Shorter shared ratio (<40%) so only old_1035 hits R050.
                (0..16)
                    .map(|j| format!("/* src_{i:04}_tail_line_{j:02}_xxxx */\n"))
                    .collect()
            };
            let content = format!("{header}{body}");
            writeln!(
                stream,
                "M 100644 inline old_{i:04}.h\ndata {}\n{content}",
                content.len()
            )?;
        }
        for name in [
            "dce100.h", "dce110.h", "dce112.h", "dce120.h", "dce80.h", "diag.h",
        ] {
            let content = format!(
                "{amd_shared}// unique {name}\nint fn_{}(void);\n",
                name.replace('.', "_")
            );
            writeln!(
                stream,
                "M 100644 inline i2c_{name}\ndata {}\n{content}",
                content.len()
            )?;
        }

        // Second commit deletes all 1,046 sources and adds `new_r50.h` (exact
        // 50% match to `old_1035.h`) + 7 competing `clk_*.h` destinations.
        writeln!(
            stream,
            "commit refs/heads/main\nmark :2\ncommitter A <a@b.test> 1700000100 +0000\ndata 7\nrenames\nfrom :1"
        )?;
        for i in 0..1040usize {
            writeln!(stream, "D old_{i:04}.h")?;
        }
        for name in [
            "dce100.h", "dce110.h", "dce112.h", "dce120.h", "dce80.h", "diag.h",
        ] {
            writeln!(stream, "D i2c_{name}")?;
        }
        let r50_tail: String = (0..10)
            .map(|j| format!("/* unique new_r050_l{j:02}__ */\n"))
            .collect();
        let r50_content = format!("{header}{r50_tail}");
        writeln!(
            stream,
            "M 100644 inline new_r50.h\ndata {}\n{r50_content}",
            r50_content.len()
        )?;
        for k in 0..7usize {
            let content = format!("{amd_shared}// new clk {k}\nint clk_fn_{k}(void);\n");
            writeln!(
                stream,
                "M 100644 inline clk_{k}.h\ndata {}\n{content}",
                content.len()
            )?;
        }
        run_fi(root, &stream)?;

        let git_raw = git_in(root, &["diff", "--raw", "-M", "-l0", "HEAD~1", "HEAD"])?;
        let expected: Vec<String> = String::from_utf8_lossy(&git_raw)
            .lines()
            .map(|l| {
                let cols: Vec<&str> = l.split('\t').collect();
                let status = cols[0].split_whitespace().last().unwrap_or("");
                format!("{status}\t{}", cols[1..].join("\t"))
            })
            .collect();
        // Verify the oracle itself actually exercised the R050 boundary on a
        // source past 1,024!
        assert!(
            expected
                .iter()
                .any(|row| row == "R050\told_1035.h\tnew_r50.h"),
            "{hash}: oracle fixture must emit R050 for old_1035.h -> new_r50.h; got {:?}",
            expected
                .iter()
                .filter(|r| r.contains("new_r50.h"))
                .collect::<Vec<_>>()
        );

        let repo = Repository::discover(root)?;
        let filter = DiffFilter::default();
        let report = repo.diff_report(
            DiffSource::Trees(BStr::new(b"HEAD~1"), BStr::new(b"HEAD")),
            &[],
            &DiffRequest {
                raw: true,
                renames: Some(50),
                similarity: SimilarityOptions {
                    rename_limit: Some(0),
                    ..Default::default()
                },
                ..base_diff_request(&filter)
            },
        )?;
        let actual: Vec<String> = report
            .raw
            .iter()
            .map(|row| {
                let status = match (row.status, row.similarity) {
                    (b'R' | b'C', Some(score)) => format!("{}{score:03}", row.status as char),
                    _ => format!("{}", row.status as char),
                };
                match &row.from {
                    Some(from) => format!(
                        "{status}\t{}\t{}",
                        String::from_utf8_lossy(from),
                        String::from_utf8_lossy(&row.path)
                    ),
                    None => format!("{status}\t{}", String::from_utf8_lossy(&row.path)),
                }
            })
            .collect();
        assert_eq!(
            actual, expected,
            "{hash}: crowded 4-slot + >1,024 R050 renames must match C Git 100%"
        );
    }
    Ok(())
}
