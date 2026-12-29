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
