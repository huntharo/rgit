use crate::support::{Result, git, git_command, rgit};

#[test]
fn bare_last_modified_uses_root_relative_paths() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &["init", "--bare", "-qb", "main", "--object-format", hash],
        )?;
        let stream = b"commit refs/heads/main\ncommitter A <a@example.com> 1700000000 +0000\ndata 4\none\nM 100644 inline dir/file\ndata 2\na\n\ncommit refs/heads/main\ncommitter A <a@example.com> 1700000100 +0000\ndata 4\ntwo\nM 100644 inline top\ndata 2\nb\n\ndone\n";
        let import =
            crate::wave6_support::pipe(git_command(root).args(["fast-import", "--quiet"]), stream)?;
        assert!(import.status.success(), "{import:?}");
        let has_command = git_command(root)
            .args(["last-modified", "HEAD"])
            .output()?
            .status
            .success();
        for args in [
            &["last-modified"][..],
            &["last-modified", "HEAD"],
            &["last-modified", "-r", "-z", "HEAD", "--", "dir/"],
            &["last-modified", "HEAD~1..HEAD", "--", "dir"],
        ] {
            let actual = rgit(root, args)?;
            assert!(actual.status.success(), "{args:?}: {actual:?}");
            assert!(!actual.stdout.is_empty());
            if has_command {
                assert_eq!(actual.stdout, git(root, args)?.stdout, "{hash} {args:?}");
            }
        }
    }
    Ok(())
}

#[test]
fn bisect_merge_weights_and_shared_subtrees_match_git() -> Result {
    use std::fmt::Write;
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &["init", "--bare", "-qb", "main", "--object-format", hash],
        )?;
        let mut stream = String::new();
        // Repeated diamonds with a shared root and duplicated subtrees.
        for i in 1..=61 {
            let branch = if i % 3 == 2 { "topic" } else { "main" };
            writeln!(
                stream,
                "commit refs/heads/{branch}\nmark :{i}\ncommitter A <a@a> {} +0000\ndata 1\nx",
                1700000000 + i
            )?;
            if i == 1 {
                writeln!(stream, "M 100644 inline fixed/sub/file\ndata 4\ncold")?;
            } else {
                let parent = if i % 3 == 0 { i - 2 } else { i - 1 };
                writeln!(stream, "from :{parent}")?;
                if i % 3 == 1 {
                    writeln!(stream, "merge :{}", i - 2)?;
                }
            }
            writeln!(stream, "M 100644 inline hot/file\ndata 4\n{i:04}\n")?;
        }
        let out = crate::wave6_support::pipe(
            git_command(root).args(["fast-import", "--quiet"]),
            stream.as_bytes(),
        )?;
        assert!(out.status.success(), "{out:?}");
        for graph in [false, true] {
            if graph {
                git(root, &["repack", "-adq"])?;
                git(root, &["commit-graph", "write", "--reachable"])?;
            }
            for args in [
                &["rev-list", "--bisect", "HEAD~32..HEAD"][..],
                &["rev-list", "--bisect-all", "HEAD~39..HEAD"],
                &["rev-list", "--bisect-vars", "HEAD~32..HEAD"],
                &[
                    "rev-list",
                    "--objects",
                    "--no-object-names",
                    "-n",
                    "10",
                    "HEAD",
                ],
                &["ls-tree", "-r", "-l", "--abbrev", "HEAD", "--", "fixed/"],
            ] {
                let actual = rgit(root, args)?;
                assert!(actual.status.success(), "{args:?}: {actual:?}");
                assert_eq!(
                    String::from_utf8(actual.stdout)?,
                    String::from_utf8(git(root, args)?.stdout)?,
                    "{hash} graph={graph} {args:?}"
                );
            }
        }
    }
    Ok(())
}
