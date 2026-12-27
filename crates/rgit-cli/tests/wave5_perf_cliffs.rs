//! PWR-1040. Independent C Git oracles for the Linux read hot paths.
use crate::support::{Result, git, git_command, rgit};
use std::{fs, io::Write, path::Path, process::Stdio};

fn compare(root: &Path, args: &[&str]) -> Result {
    let expected = git(root, args)?;
    let actual = rgit(root, args)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?} {actual:?}"
    );
    assert_eq!(actual.stderr, expected.stderr, "{args:?}");
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    Ok(())
}

#[test]
fn packed_mailmap_sources_and_non_following_worktree() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &["init", "-qb", "main", &format!("--object-format={hash}")],
        )?;
        fs::create_dir(root.join("maps"))?;
        let mapping = |name| format!("{name} <new@example.invalid> <test@example.invalid>\n");
        fs::write(root.join(".mailmap"), mapping("Root"))?;
        fs::write(root.join("maps/other"), mapping("Blob"))?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;
        let bare = dir.path().join("mirror.git");
        git(
            root,
            &["clone", "-q", "--bare", "--no-local", ".", "mirror.git"],
        )?;
        let check = |repo: &Path| -> Result {
            compare(repo, &["check-mailmap", "Test <test@example.invalid>"])?;
            compare(repo, &["log", "-n", "5", "--use-mailmap"])?;
            compare(repo, &["log", "-n", "1", "--format=%aN <%aE>"])?;
            Ok(())
        };
        check(&bare)?;
        check(root)?;
        for repo in [&bare as &Path, root] {
            git(repo, &["config", "mailmap.blob", "HEAD:maps/other"])?;
            check(repo)?;
            let file = repo.join("extra");
            fs::write(&file, mapping("File"))?;
            git(
                repo,
                &["config", "mailmap.file", file.to_str().ok_or("file path")?],
            )?;
            check(repo)?;
        }
        #[cfg(unix)]
        {
            git(root, &["config", "--unset", "mailmap.file"])?;
            git(root, &["config", "--unset", "mailmap.blob"])?;
            fs::remove_file(root.join(".mailmap"))?;
            std::os::unix::fs::symlink("extra", root.join(".mailmap"))?;
            check(root)?;
            compare(root, &["blame", "HEAD", "--", "maps/other"])?;
            compare(root, &["shortlog", "-sn", "HEAD"])?;
            compare(root, &["log", "-n", "1", "--format=%H"])?;
            compare(root, &["log", "-n", "1", "--no-mailmap", "--format=%aN"])?;
        }
    }
    Ok(())
}

#[test]
fn ranged_merges_and_ref_filters_match_with_and_without_graphs() -> Result {
    for (hash, backend) in [("sha1", "files"), ("sha256", "reftable")] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &[
                "init",
                "-qb",
                "main",
                &format!("--object-format={hash}"),
                &format!("--ref-format={backend}"),
            ],
        )?;
        fs::create_dir_all(root.join("cold/sub"))?;
        fs::write(root.join("cold/sub/copied"), "in another tree\n")?;
        fs::write(root.join("base"), "base")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;
        git(root, &["tag", "-am", "first", "start"])?;
        git(root, &["checkout", "-qb", "side"])?;
        fs::write(root.join("side"), vec![b'x'; 1024])?;
        git(root, &["add", "side"])?;
        git(root, &["commit", "-qm", "side"])?;
        git(root, &["tag", "right"])?;
        git(root, &["checkout", "-q", "main"])?;
        fs::write(root.join("base"), "changed")?;
        git(root, &["commit", "-qam", "left"])?;
        git(root, &["tag", "left"])?;
        git(root, &["merge", "--no-ff", "-qm", "merge", "side"])?;
        git(root, &["tag", "-am", "merged", "joined"])?;
        git(root, &["repack", "-adq"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;
        fs::create_dir(root.join("new"))?;
        fs::copy(root.join("cold/sub/copied"), root.join("new/duplicate"))?;
        fs::write(root.join("new/fresh"), "a fresh blob\n")?;
        git(root, &["add", "new"])?;
        git(root, &["commit", "-qm", "copy"])?;
        git(root, &["tag", "tip"])?;
        for step in 0..3 {
            match step {
                1 => {
                    git(
                        root,
                        &["commit-graph", "write", "--split=no-merge", "--reachable"],
                    )?;
                }
                2 => {
                    git(root, &["config", "core.commitGraph", "false"])?;
                }
                _ => {}
            }
            for args in [
                &["tag", "--contains", "right"][..],
                &["tag", "--no-contains", "left"],
                &["tag", "--merged", "right"],
                &["tag", "--no-merged", "left"],
                &["branch", "--contains", "left"],
                &["branch", "--merged", "right"],
                &[
                    "for-each-ref",
                    "--contains=right",
                    "--no-contains=left",
                    "--format=%(refname)",
                ],
                &[
                    "for-each-ref",
                    "--merged=joined",
                    "--no-merged=right",
                    "--format=%(refname)",
                ],
            ] {
                compare(root, args)?;
            }
            let (result, work) = rgit_core::measure_status_perf(|| {
                compare(root, &["grep", "another", "HEAD", "--", "cold/"])
            });
            result?;
            assert_eq!(work.tree_reads, 3, "only root, cold and cold/sub: {work:?}");
            for range in ["HEAD~1..HEAD", "left..HEAD", "right..joined"] {
                compare(root, &["rev-list", "--objects", range])?;
                for option in [
                    "--filter=tree:0",
                    "--filter=blob:none",
                    "--filter=blob:limit=1k",
                    "--disk-usage",
                ] {
                    compare(root, &["rev-list", "--objects", option, range])?;
                }
            }
        }
    }
    Ok(())
}

#[test]
fn positional_pack_sizes_with_and_without_reverse_table() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                &format!("--object-format={hash}"),
            ],
        )?;
        let mut child = git_command(root)
            .args([
                "-c",
                "pack.writeReverseIndex=true",
                "fast-import",
                "--quiet",
            ])
            .stdin(Stdio::piped())
            .spawn()?;
        let mut input = std::io::BufWriter::new(child.stdin.take().ok_or("stdin")?);
        // Force positional (.idx >= 1 MiB) access. Keep the result small.
        for i in 0..38000 {
            writeln!(input, "blob\ndata 8\n{i:08}")?;
        }
        writeln!(
            input,
            "commit refs/heads/main\ncommitter A <a@a> 1 +0000\ndata 1\nx\nM 100644 inline file\ndata 3\nend\n"
        )?;
        input.flush()?;
        drop(input);
        assert!(child.wait()?.success());
        let pack = root.join("objects/pack");
        let index = fs::read_dir(&pack)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|path| path.extension().is_some_and(|ext| ext == "idx"))
            .ok_or("pack index")?;
        assert!(index.metadata()?.len() >= 1024 * 1024);
        let reverse = index.with_extension("rev");
        if !reverse.exists() {
            git(
                root,
                &[
                    "index-pack",
                    "--rev-index",
                    index.with_extension("pack").to_str().ok_or("pack path")?,
                ],
            )?;
        }
        let args = ["rev-list", "--objects", "--disk-usage", "HEAD"];
        rgit_core::store::reset_hotpath_counters();
        compare(root, &args)?;
        let work = rgit_core::store::hotpath_counters();
        assert_eq!(work.rev_list_blob_reads, 0, "{work:?}");
        assert_eq!(work.rev_list_tree_reads, 1, "{work:?}");
        let mut damaged = fs::read(&reverse)?;
        fs::remove_file(&reverse)?;
        compare(root, &args)?;
        damaged[12] ^= 1;
        fs::write(&reverse, &damaged)?;
        assert!(!rgit(root, &args)?.status.success());
        damaged[12] ^= 1;
        fs::write(&reverse, &damaged)?;

        // Ask C Git for the selected record's location. Damage its payload
        // while leaving the pack trailer and both indexes intact.
        let file = index.with_extension("pack");
        let id = git(root, &["rev-parse", "HEAD:file"])?;
        let summary = git(
            root,
            &["verify-pack", "-v", index.to_str().ok_or("index path")?],
        )?;
        let offset: usize = std::str::from_utf8(&summary.stdout)?
            .lines()
            .find(|line| line.as_bytes().starts_with(id.stdout.trim_ascii()))
            .and_then(|line| line.split_ascii_whitespace().nth(4))
            .ok_or("blob offset")?
            .parse()?;
        let mut bytes = fs::read(&file)?;
        // Preserve the zlib header, damage the compressed body.
        bytes[offset + 4] ^= 1;
        fs::remove_file(&file)?;
        fs::write(file, bytes)?;
        for with_reverse in [true, false] {
            if !with_reverse {
                fs::remove_file(&reverse)?;
            }
            for option in ["--filter=blob:limit=2", "--disk-usage"] {
                let output = rgit(root, &["rev-list", "--objects", option, "HEAD"])?;
                assert!(
                    !output.status.success() && output.stdout.is_empty(),
                    "{hash} {option} reverse={with_reverse} accepted a damaged record: {output:?}"
                );
            }
        }
    }
    Ok(())
}

// Grow the unrelated directories and the number of tips independently
// before growing both. Measure the whole CLI invocation, including output.
#[test]
fn bounded_reads_and_batched_positive_and_negative_filters() -> Result {
    use rgit_core::store::{hotpath_counters, reset_hotpath_counters};
    for (n, width) in [(16, 16), (16, 64), (32, 32), (64, 16), (64, 64)] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "--bare", "-qb", "main"])?;
        let mut import = git_command(root)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .spawn()?;
        let mut input = import.stdin.take().ok_or("stdin")?;
        for i in 1..=n {
            writeln!(
                input,
                "commit refs/heads/main\nmark :{i}\ncommitter A <a@a> {} +0000\ndata 1\nx",
                1700000000 + i
            )?;
            if i == 1 {
                writeln!(input, "M 100644 inline .mailmap\ndata 14\nB <b@b> <a@a>\n")?;
                for j in 0..width {
                    writeln!(input, "M 100644 inline cold/{j}/f\ndata 4\n{j:04}")?;
                }
            }
            writeln!(input, "M 100644 inline hot/file\ndata 9\nhot {i:04}\n\n")?;
        }
        for i in 1..=n {
            writeln!(
                input,
                "reset refs/tags/t{i}\nfrom :{i}\n\nreset refs/heads/b{i}\nfrom :{i}\n"
            )?;
        }
        drop(input);
        assert!(import.wait()?.success());
        git(root, &["commit-graph", "write", "--reachable"])?;
        let measure = |args: &[&str]| -> Result<_> {
            reset_hotpath_counters();
            compare(root, args)?;
            let work = hotpath_counters();
            assert_eq!(work.pack_verifies, 0, "{args:?} {work:?}");
            Ok(work)
        };
        for args in [
            &["check-mailmap", "A <a@a>"][..],
            &["log", "-n5", "--use-mailmap", "--format=%aN"],
            &["log", "-n1", "--dirstat"],
            &["grep", "hot", "HEAD", "--", "hot/"],
            &["merge-base", "--is-ancestor", "HEAD~1", "HEAD"],
            &["blame", "-L1,1", "HEAD", "--", "hot/file"],
            &["rev-list", "--objects", "--filter=tree:0", "HEAD~1..HEAD"],
        ] {
            let w = measure(args)?;
            match args[0] {
                "grep" => assert_eq!(w.grep_paths, 1),
                "blame" => assert!((1..=6).contains(&w.blame_tree_scans)),
                "log" | "check-mailmap" => assert_eq!((w.odb_tree_reads, w.odb_blob_reads), (1, 1)),
                _ => {}
            }
            assert!(
                w.odb_commit_reads <= 16 && w.odb_tree_reads <= 10 && w.odb_blob_reads <= 6,
                "{n} {args:?} {w:?}"
            );
        }
        for opt in [
            "--filter=blob:none",
            "--filter=blob:limit=8",
            "--disk-usage",
        ] {
            let w = measure(&["rev-list", "--objects", opt, "HEAD~1..HEAD"])?;
            assert!((1..=2).contains(&w.graph_visited_nodes), "{w:?}");
            assert_eq!(w.rev_list_tree_reads, 2, "{w:?}");
            assert!(
                w.rev_list_blob_reads <= usize::from(opt != "--filter=blob:none"),
                "{w:?}"
            );
        }
        let t = format!("t{}", n / 2);
        for cmd in ["tag", "branch", "for-each-ref"] {
            for flag in ["--contains", "--no-contains", "--merged", "--no-merged"] {
                let w = measure(&[cmd, flag, &t])?;
                assert!(
                    (1..=2 * n).contains(&w.graph_visited_nodes)
                        && w.odb_commit_reads <= 4 * n + 8
                        && w.pack_record_reads <= 5 * n + 8,
                    "{n} {cmd} {flag} {w:?}"
                );
            }
        }
        let graph = root.join("objects/info/commit-graph");
        let mut bytes = fs::read(&graph)?;
        fs::rename(&graph, graph.with_extension("saved"))?;
        *bytes.last_mut().ok_or("graph")? ^= 1;
        let args = ["tag", "--contains", &t];
        let expected = git(root, &args)?.stdout;
        for damage in [&bytes[..7], &bytes[..]] {
            fs::write(&graph, damage)?;
            let output = rgit(root, &args)?;
            assert!(output.status.success(), "{output:?}");
            assert_eq!(output.stdout, expected);
        }
    }
    Ok(())
}

#[test]
fn bitmap_listing_does_not_replace_disk_usage() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = crate::support::fixture(hash)?;
        let root = dir.path();
        git(root, &["repack", "-adb"])?;
        compare(
            root,
            &[
                "rev-list",
                "--objects",
                "--use-bitmap-index",
                "--disk-usage",
                "HEAD",
            ],
        )?;
    }
    Ok(())
}

#[test]
fn review_virtual_empty_tree_has_zero_physical_size() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(
            root,
            &["init", "--bare", "-qb", "main", "--object-format", hash],
        )?;
        let tree = String::from_utf8(git(root, &["hash-object", "-t", "tree", "--stdin"])?.stdout)?;
        let commit = git(root, &["commit-tree", tree.trim(), "-m", "empty"])?;
        git(
            root,
            &[
                "update-ref",
                "HEAD",
                std::str::from_utf8(&commit.stdout)?.trim(),
            ],
        )?;
        assert!(
            !root
                .join("objects")
                .join(&tree[..2])
                .join(tree[2..].trim())
                .exists()
        );
        compare(root, &["rev-list", "--objects", "--disk-usage", "HEAD"])?;
    }
    Ok(())
}

#[test]
fn review_size_filter_verifies_loose_and_small_pack_payloads() -> Result {
    for hash in ["sha1", "sha256"] {
        for packed in [false, true] {
            let tmp = crate::support::fixture(hash)?;
            let root = tmp.path();
            let id = String::from_utf8(git(root, &["rev-parse", "HEAD:file.txt"])?.stdout)?;
            let args = ["rev-list", "--objects", "--filter=blob:limit=2", "HEAD"];
            let objects = root.join(".git/objects");
            let (file, offset) = if packed {
                git(root, &["repack", "-adq"])?;
                let idx = fs::read_dir(objects.join("pack"))?
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .find(|p| p.extension().is_some_and(|e| e == "idx"))
                    .ok_or("missing pack")?;
                let list = git(root, &["verify-pack", "-v", idx.to_str().ok_or("path")?])?;
                let row = std::str::from_utf8(&list.stdout)?
                    .lines()
                    .find(|l| l.starts_with(id.trim()))
                    .ok_or("blob record")?;
                let cols = row.split_ascii_whitespace().collect::<Vec<_>>();
                (
                    idx.with_extension("pack"),
                    cols[4].parse::<usize>()? + cols[3].parse::<usize>()? - 1,
                )
            } else {
                let path = objects.join(&id[..2]).join(id[2..].trim());
                let len = fs::metadata(&path)?.len() as usize;
                (path, len - 1)
            };
            compare(root, &args)?;
            let mut bytes = fs::read(&file)?;
            bytes[offset] ^= 1;
            fs::remove_file(&file)?;
            fs::write(file, bytes)?;
            let out = rgit(root, &args)?;
            assert!(
                !out.status.success() && out.stdout.is_empty(),
                "{hash} packed={packed} {out:?}"
            );
        }
    }
    Ok(())
}
