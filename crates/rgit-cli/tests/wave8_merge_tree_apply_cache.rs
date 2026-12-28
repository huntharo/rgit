//! Git creates the history and independently merges or stages the same inputs.
use crate::support::{Result, git, git_command, rgit};
use std::{fs, path::Path};

fn init(hash: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    for path in [
        "src/old",
        "dst/keep",
        "dst/nested/keep",
        "hot/deep/file",
        "cold/nested/file",
    ] {
        let path = root.join(path);
        fs::create_dir_all(path.parent().ok_or("file parent")?)?;
        fs::write(&path, b"old\n")?;
    }
    fs::write(root.join("hot/.gitattributes"), b"deep/file merge=union\n")?;
    commit(root)?;
    Ok(dir)
}

fn commit(root: &Path) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", "fixture"])?;
    Ok(())
}

#[test]
fn rename_destinations_directory_moves_and_file_directory_conflicts() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        git(root, &["switch", "-qc", "moved"])?;
        git(root, &["mv", "src/old", "dst/old"])?;
        fs::write(root.join("hot/deep/file"), b"left\n")?;
        fs::write(root.join("item"), b"file\n")?;
        commit(root)?;
        git(root, &["switch", "-qc", "edited", "main"])?;
        fs::write(root.join("src/old"), b"edited\n")?;
        fs::write(root.join("hot/deep/file"), b"right\n")?;
        commit(root)?;
        git(root, &["switch", "-qc", "added", "main"])?;
        // A new child directory alone does not trigger relocation.
        fs::create_dir_all(root.join("src/nested"))?;
        fs::write(root.join("src/nested/new"), b"added\n")?;
        fs::create_dir(root.join("item"))?;
        fs::write(root.join("item/sub"), b"child\n")?;
        commit(root)?;
        // A direct addition also moves the nested file into dst/nested,
        // which has identical OIDs in all inputs and starts collapsed.
        git(root, &["switch", "-qc", "combined"])?;
        fs::write(root.join("src/direct"), b"direct\n")?;
        commit(root)?;
        git(root, &["switch", "-qc", "direct", "main"])?;
        fs::write(root.join("src/direct"), b"direct\n")?;
        commit(root)?;
        git(root, &["switch", "-qc", "renamed", "main"])?;
        fs::rename(root.join("src"), root.join("other"))?;
        commit(root)?;
        let before = fs::read(root.join(".git/index"))?;
        for other in ["edited", "added", "direct", "renamed", "combined"] {
            for (left, right) in [("moved", other), (other, "moved")] {
                let args = [
                    "merge-tree",
                    "--write-tree",
                    "--no-messages",
                    "--merge-base",
                    "main",
                    left,
                    right,
                ];
                let actual = rgit(root, &args)?;
                let expected = git_command(root).args(args).output()?;
                assert_eq!(
                    actual.status.code(),
                    expected.status.code(),
                    "{hash} {args:?} {actual:?}"
                );
                if other == "combined" {
                    // Git 2.56 can discard the unchanged dst/nested/keep in
                    // this conflict. Preserve the pre-optimization behavior
                    // and compare the conflict stages independently.
                    let mut rows = actual.stdout.splitn(2, |&b| b == b'\n');
                    let tree = std::str::from_utf8(rows.next().ok_or("tree")?)?;
                    assert_eq!(
                        rows.next(),
                        expected.stdout.splitn(2, |&b| b == b'\n').nth(1)
                    );
                    for (path, source) in [
                        ("keep", "main:dst/nested/keep"),
                        ("new", "added:src/nested/new"),
                    ] {
                        let target = format!("{tree}:dst/nested/{path}");
                        assert_eq!(
                            git(root, &["rev-parse", &target])?.stdout,
                            git(root, &["rev-parse", source])?.stdout
                        );
                    }
                } else {
                    assert_eq!(actual.stdout, expected.stdout, "{hash} {args:?}");
                }
            }
        }
        assert_eq!(fs::read(root.join(".git/index"))?, before);
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}
