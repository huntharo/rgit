//! Black-box range parity with a cold, shared subtree and independent roots.
use crate::support::{Result, git, git_command, rgit};
use std::{fs, io::Write, path::Path, process::Stdio};

fn compare(root: &Path, args: &[&str]) -> Result {
    let expected = git(root, args)?;
    let actual = rgit(root, args)?;
    assert!(actual.status.success(), "{args:?} {actual:?}");
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    Ok(())
}

fn imported(hash: &str, stream: &[u8]) -> Result<tempfile::TempDir> {
    let dest = tempfile::tempdir()?;
    let root = dest.path();
    git(
        root,
        &["init", "--bare", "-qb", "main", "--object-format", hash],
    )?;
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing stdin")?
        .write_all(stream)?;
    assert!(child.wait()?.success());
    git(root, &["fsck", "--strict"])?;
    Ok(dest)
}

#[test]
fn history_ranges_match_git_across_formats() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        fs::create_dir_all(root.join("cold/nested"))?;
        for i in 0..300 {
            fs::write(
                root.join(format!("cold/nested/{i}")),
                format!("value {i}\n"),
            )?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;
        git(root, &["branch", "base"])?;
        for (branch, file) in [("main", "hot"), ("other", "side")] {
            if branch == "other" {
                git(root, &["switch", "-qc", branch, "base"])?;
            }
            fs::write(root.join(file), file)?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", branch])?;
        }
        git(root, &["switch", "-q", "main"])?;
        git(root, &["merge", "--no-ff", "--no-commit", "other"])?;
        fs::remove_file(root.join("side"))?;
        fs::create_dir(root.join("side"))?;
        fs::write(root.join("side/file"), b"child")?;
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-qm", "join"])?;
        git(root, &["repack", "-adq"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;
        for args in [
            &["cherry", "base", "HEAD"][..],
            &["cherry", "other", "main"],
            &["rev-list", "--objects", "-n", "3", "HEAD"],
            &["rev-list", "--objects", "base..HEAD"],
            &["fast-export", "base..other"],
        ] {
            compare(root, args)?;
        }
        // With the first parent excluded, "from" points to a file which
        // becomes a directory. A late delete would also remove its child.
        let cut = rgit(root, &["fast-export", "main^..main"])?;
        assert!(cut.status.success(), "{cut:?}");
        let copy = imported(hash, &cut.stdout)?;
        let tree = ["rev-parse", "main^{tree}"];
        assert_eq!(git(copy.path(), &tree)?.stdout, git(root, &tree)?.stdout);
        let args = ["fast-export", "base..HEAD"];
        let actual = rgit(root, &args)?;
        assert!(actual.status.success(), "{actual:?}");
        // In a multi-root range Git's stream can implicitly attach the
        // second root to the first. Preserve the source DAG instead.
        let copy = imported(hash, &actual.stdout)?;
        for rev in ["main", "main^1", "main^2"] {
            let tree = format!("{rev}^{{tree}}");
            let args = ["rev-parse", tree.as_str()];
            assert_eq!(git(copy.path(), &args)?.stdout, git(root, &args)?.stdout);
        }
        assert_eq!(
            git(
                copy.path(),
                &["rev-list", "--max-parents=0", "--count", "main"]
            )?
            .stdout,
            b"2\n"
        );

        let actual = rgit(root, &["bundle", "create", "native", "base..HEAD"])?;
        assert!(actual.status.success(), "{actual:?}");
        git(root, &["bundle", "create", "oracle", "base..HEAD"])?;
        compare(root, &["bundle", "verify", "native"])?;
        assert_eq!(
            git(root, &["bundle", "verify", "oracle"])?.stdout,
            git(root, &["bundle", "verify", "native"])?.stdout
        );
        let bundle = root.join("native");
        for native in [false, true] {
            let dest = tempfile::tempdir()?;
            git(
                dest.path(),
                &["init", "--bare", "-qb", "main", "--object-format", hash],
            )?;
            git(
                dest.path(),
                &["fetch", "-q", root.to_str().ok_or("path")?, "base:base"],
            )?;
            let args = ["bundle", "unbundle", bundle.to_str().ok_or("path")?];
            if native {
                let result = rgit(dest.path(), &args)?;
                assert!(result.status.success(), "{result:?}");
            } else {
                git(dest.path(), &args)?;
            }
            let head = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
            git(dest.path(), &["fsck", "--strict", head.trim()])?;
        }

        // A packed batch with hundreds of hits must still surface a miss.
        fs::write(root.join("absent"), b"never stored")?;
        let id = String::from_utf8(git(root, &["hash-object", "absent"])?.stdout)?;
        let entry = format!("100644,{},absent", id.trim());
        git(root, &["update-index", "--add", "--cacheinfo", &entry])?;
        let tree = String::from_utf8(git(root, &["write-tree", "--missing-ok"])?.stdout)?;
        let tip =
            String::from_utf8(git(root, &["commit-tree", "-m", "missing", tree.trim()])?.stdout)?;
        let args = ["rev-list", "--objects", "-n", "1", tip.trim()];
        let oracle = git_command(root).args(args).output()?;
        let actual = rgit(root, &args)?;
        assert_eq!(oracle.status.code(), Some(128));
        assert_eq!(actual.status.code(), oracle.status.code());
        assert!(String::from_utf8_lossy(&actual.stderr).contains(id.trim()));
        let quiet = ["rev-list", "--objects", "--quiet", tip.trim()];
        let result = rgit(root, &quiet)?;
        assert_eq!(
            result.status.code(),
            git_command(root).args(quiet).output()?.status.code()
        );
        assert!(
            !result.status.success() && result.stdout.is_empty(),
            "{result:?}"
        );
    }
    Ok(())
}
