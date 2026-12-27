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
        bytes[offset + 2] ^= 1;
        fs::remove_file(&file)?;
        fs::write(file, bytes)?;
        let error = rgit(root, &args)?;
        assert!(
            !error.status.success() && error.stdout.is_empty(),
            "{error:?}"
        );
    }
    Ok(())
}
