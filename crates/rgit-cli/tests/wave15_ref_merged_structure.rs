//! Wave 15. Verify work as well as the bytes returned by the CLI.
use crate::support::{Result, git, git_command, same};
use rgit_core::store::{hotpath_counters, reset_hotpath_counters};
use std::{fs, io::Write, process::Stdio};

#[test]
fn shared_graph_work_is_independent_of_alias_count() -> Result {
    for hash in ["sha1", "sha256"] {
        let temp = tempfile::tempdir()?;
        let src = temp.path();
        git(
            src,
            &["init", "-qb", "main", &format!("--object-format={hash}")],
        )?;
        fs::write(src.join("file"), "data")?;
        git(src, &["add", "file"])?;
        git(src, &["commit", "-qm", "base"])?;
        git(src, &["tag", "-am", "first", "start"])?;
        git(src, &["tag", "-am", "tree", "tree", "HEAD^{tree}"])?;
        git(src, &["tag", "data", "HEAD:file"])?;
        git(src, &["branch", "side"])?;
        for _ in 0..16 {
            git(src, &["commit", "--allow-empty", "-qm", "advance"])?;
        }
        git(src, &["checkout", "-q", "side"])?;
        git(src, &["commit", "--allow-empty", "-qm", "side"])?;
        git(src, &["checkout", "-q", "main"])?;
        git(src, &["gc", "-q"])?;
        git(src, &["commit-graph", "write", "--reachable"])?;
        git(
            src,
            &["clone", "-q", "--shared", "--bare", ".", "shared.git"],
        )?;
        let dir = src.join("shared.git");
        let root = dir.as_path();
        let mut previous = None;
        let mut count = 0;
        for n in [8, 16, 32] {
            let mut child = git_command(root)
                .args(["update-ref", "--stdin"])
                .stdin(Stdio::piped())
                .spawn()?;
            let mut input = child.stdin.take().ok_or("stdin")?;
            for i in count..n {
                writeln!(input, "create refs/heads/b-{i} start^{{commit}}")?;
                writeln!(input, "create refs/tags/t-{i} start")?;
            }
            drop(input);
            assert!(child.wait()?.success());
            count = n;
            let mut measured = Vec::new();
            for flag in ["--merged", "--no-merged", "--contains", "--no-contains"] {
                reset_hotpath_counters();
                same(
                    root,
                    &[
                        "for-each-ref",
                        flag,
                        if flag.ends_with("contains") {
                            "start"
                        } else {
                            "HEAD"
                        },
                    ],
                )?;
                let w = hotpath_counters();
                assert!(
                    w.graph_visited_nodes > 0 && w.odb_commit_reads <= 6,
                    "{flag} {w:?}"
                );
                measured.push((w.graph_visited_nodes, w.odb_commit_reads, w.object_reads));
            }
            if let Some(before) = previous.replace(measured.clone()) {
                assert_eq!(before, measured);
            }
        }
        for options in [
            ["--merged=main", "--merged=side", "--no-merged=start"],
            ["--no-merged=main", "--no-merged=side", "--contains=start"],
            ["--contains=side", "--contains=main", "--no-contains=side"],
        ] {
            same(root, &["for-each-ref", options[0], options[1], options[2]])?;
        }
    }
    Ok(())
}

#[test]
fn structure_scans_one_record_per_object_and_counts_only_reachable() -> Result {
    for hash in ["sha1", "sha256"] {
        for n in [32usize, 64, 128] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(
                root,
                &["init", "-qb", "main", &format!("--object-format={hash}")],
            )?;
            let supported = git_command(root)
                .args(["repo", "structure"])
                .output()?
                .status
                .success();
            for i in 0..n {
                fs::write(root.join(format!("entry-{i:03}")), vec![i as u8; 1030 + i])?;
            }
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", "base"])?;
            git(root, &["tag", "-am", "note", "start"])?;
            git(root, &["checkout", "-qb", "unused"])?;
            fs::write(root.join("hidden"), vec![b'x'; 9000])?;
            git(root, &["add", "hidden"])?;
            git(root, &["commit", "-qm", "other"])?;
            git(root, &["checkout", "-q", "main"])?;
            git(root, &["repack", "-adf", "--window=0"])?;
            git(root, &["branch", "-D", "unused"])?;
            reset_hotpath_counters();
            let out = crate::support::rgit(root, &["repo", "structure", "--format=lines"])?;
            assert!(out.status.success(), "{out:?}");
            let w = hotpath_counters();
            assert_eq!(w.pack_headers, n + 6, "{w:?}");
            assert_eq!(w.pack_record_reads, n + 6, "{w:?}");
            assert_eq!(w.odb_blob_reads, 0);
            let text = String::from_utf8(out.stdout)?;
            assert!(
                text.contains(&format!("objects.blobs.count={n}\n")),
                "{text}"
            );
            assert!(text.contains("objects.commits.count=1\n"), "{text}");
            if supported && !cfg!(windows) {
                same(root, &["repo", "structure"])?;
                same(root, &["repo", "structure", "--format=lines"])?;
                same(root, &["repo", "structure", "--format=nul"])?;
            }
        }
    }
    Ok(())
}

#[test]
fn packed_tree_deltas_preserve_counts_and_maximum_ties() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-qb", "main"])?;
    for i in 0..100 {
        fs::write(root.join(format!("f{i:03}")), format!("{i:04}"))?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    for i in [0, 52, 99, 13, 41] {
        fs::write(root.join(format!("f{i:03}")), format!("change-{i}"))?;
        git(root, &["commit", "-qam", "edit"])?;
    }
    git(root, &["repack", "-adf"])?;
    let supported = git_command(root)
        .args(["repo", "structure"])
        .output()?
        .status
        .success();
    for packs in 0..=2 {
        if packs == 2 {
            fs::write(root.join("f042"), "new pack")?;
            git(root, &["commit", "-qam", "incremental"])?;
            git(root, &["repack", "-d"])?;
        }
        if packs > 0 {
            git(root, &["multi-pack-index", "write"])?;
        }
        let args = ["repo", "structure", "--format=lines"];
        if supported && !cfg!(windows) {
            same(root, &args)?;
            same(root, &["repo", "structure"])?;
            same(root, &["repo", "structure", "-z"])?;
        }
        reset_hotpath_counters();
        let stats = crate::support::rgit(root, &args)?;
        let work = hotpath_counters();
        assert!(
            work.pack_headers >= 117 && work.pack_record_reads == work.pack_headers,
            "{packs}: {work:?}"
        );
        assert!(stats.status.success(), "{stats:?}");
        assert!(String::from_utf8(stats.stdout)?.contains("objects.trees.max_entries=100\n"));
    }
    Ok(())
}

#[test]
fn structure_tied_blobs_visit_direct_children_before_subdirectories() -> Result {
    for hash in ["sha1", "sha256"] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        git(
            root,
            &["init", "-qb", "main", &format!("--object-format={hash}")],
        )?;
        fs::create_dir(root.join("a"))?;
        fs::write(root.join("a/first"), "0000")?;
        fs::write(root.join("b"), "1111")?;
        fs::write(root.join("c"), "2222")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "tie"])?;
        let want = String::from_utf8(git(root, &["rev-parse", "HEAD:b"])?.stdout)?;
        let args = ["repo", "structure", "--format=lines"];
        for packed in [false, true] {
            if packed {
                git(root, &["repack", "-adq"])?;
            }
            let out = crate::support::rgit(root, &args)?;
            assert!(out.status.success(), "{out:?}");
            assert!(
                String::from_utf8(out.stdout)?
                    .contains(&format!("objects.blobs.max_size_oid={want}")),
                "{hash} packed={packed}"
            );
            if !cfg!(windows) && git_command(root).args(args).output()?.status.success() {
                same(root, &args)?;
            }
        }
    }
    Ok(())
}
