//! Git creates the history and independently merges or stages the same inputs.
use crate::support::{Result, git, git_command, rgit};
use std::{fs, path::Path};

fn init(hash: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    // A detached Git maintenance process can remove its lock during the
    // crash oracle's snapshot. Keep the fixture single-writer.
    git(root, &["config", "maintenance.auto", "false"])?;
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

const EDIT: &[u8] = b"diff --git a/hot/deep/file b/hot/deep/file\n--- a/hot/deep/file\n+++ b/hot/deep/file\n@@ -1 +1 @@\n-old\n+new\n";

fn candidate(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = rgit(root, args)?;
    assert!(output.status.success(), "{args:?} {output:?}");
    Ok(output.stdout)
}

fn check_partial(root: &Path) -> Result {
    let index = fs::read(root.join(".git/index"))?;
    let tree = index
        .windows(4)
        .position(|tag| tag == b"TREE")
        .ok_or("lost TREE")?;
    let body = &index[tree + 8..];
    assert!(body.starts_with(b"\0-1 "));
    for record in [b"cold\x001 1\n".as_slice(), b"hot\0-1 ", b"deep\0-1 "] {
        assert!(
            body.windows(record.len()).any(|s| s == record),
            "{record:?}"
        );
    }
    Ok(())
}

#[test]
fn staged_patches_invalidate_only_edited_prefixes() -> Result {
    use crate::wave6_support::{Driver, command, pipe};
    for hash in ["sha1", "sha256"] {
        for version in ["2", "4"] {
            let dir = init(hash)?;
            let root = dir.path();
            let oracle = init(hash)?;
            let expected = oracle.path();
            for repo in [root, expected] {
                let link = "a".repeat(if hash == "sha1" { 40 } else { 64 });
                git(
                    repo,
                    &[
                        "update-index",
                        "--add",
                        "--cacheinfo",
                        "160000",
                        &link,
                        "vendor/module",
                    ],
                )?;
                git(repo, &["write-tree"])?;
            }
            // Seed both IEOT and EOIE on the v4 path.
            candidate(root, &["update-index", "--index-version", version])?;
            let old = fs::read(root.join(".git/index"))?;
            assert_eq!(old[7], version.parse::<u8>()?);
            if version == "4" {
                assert!(old.windows(4).any(|w| w == b"IEOT"));
                assert!(old.windows(4).any(|w| w == b"EOIE"));
            }
            let patch = ".git/input.patch";
            fs::write(root.join(patch), EDIT)?;
            candidate(root, &["apply", "--index", patch])?;
            assert!(
                pipe(
                    command(Driver::Git, expected).args(["apply", "--index"]),
                    EDIT
                )?
                .status
                .success()
            );
            check_partial(root)?;
            let partial = fs::read(root.join(".git/index"))?;
            assert_eq!(&partial[..8], &old[..8]);
            for tag in [b"EOIE", b"IEOT"] {
                assert_eq!(
                    old.windows(4).any(|w| w == tag),
                    partial.windows(4).any(|w| w == tag)
                );
            }
            let args = ["write-tree", "--prefix=cold/"];
            assert_eq!(candidate(root, &args)?, git(expected, &args)?.stdout);
            candidate(root, &["write-tree", "--missing-ok"])?;
            assert_eq!(fs::read(root.join(".git/index"))?, partial);
            let wanted = git(expected, &["write-tree"])?.stdout;
            fs::write(root.join(".git/index.lock"), b"other writer")?;
            assert_eq!(candidate(root, &["write-tree"])?, wanted);
            assert_eq!(fs::read(root.join(".git/index.lock"))?, b"other writer");
            assert_eq!(fs::read(root.join(".git/index"))?, partial);
            fs::remove_file(root.join(".git/index.lock"))?;
            assert_eq!(candidate(root, &["write-tree"])?, wanted);
            assert_ne!(fs::read(root.join(".git/index"))?, partial);
            assert_eq!(git(root, &["write-tree"])?.stdout, wanted);
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn index_rename_invalidates_both_parents() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        // Exchange two leaves. Both directory counts remain valid, so a
        // writer cannot repair stale records just by counting their rows.
        fs::write(
            root.join(".git/move.patch"),
            concat!(
                "diff --git a/hot/deep/file b/dst/file\nsimilarity index 100%\nrename from hot/deep/file\nrename to dst/file\n",
                "diff --git a/dst/keep b/hot/deep/keep\nsimilarity index 100%\nrename from dst/keep\nrename to hot/deep/keep\n",
            ),
        )?;
        candidate(root, &["apply", "--index", ".git/move.patch"])?;
        check_partial(root)?;
        for (path, exists) in [
            ("dst/file", true),
            ("dst/keep", false),
            ("hot/deep/file", false),
            ("hot/deep/keep", true),
        ] {
            assert_eq!(root.join(path).exists(), exists, "{path}");
        }
        let image = fs::read(root.join(".git/index"))?;
        assert!(
            image.windows(7).any(|w| w == b"dst\0-1 "),
            "destination still cached"
        );
        let actual = candidate(root, &["write-tree"])?;
        git(root, &["read-tree", "HEAD"])?;
        git(root, &["add", "-A"])?;
        assert_eq!(actual, git(root, &["write-tree"])?.stdout);
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn interrupted_apply_and_tree_refresh_preserve_published_images() -> Result {
    use crate::lifecycle_support::crash::crash;
    for hash in ["sha1", "sha256"] {
        for (cut, refresh) in [
            ("apply.journal-published", "lock.before-rename"),
            ("apply.worktree-published", "lock.before-rename"),
            ("apply.index-published", "lock.after-rename"),
        ] {
            let dir = init(hash)?;
            let root = dir.path();
            let index = root.join(".git/index");
            let old = fs::read(&index)?;
            fs::write(root.join(".git/input.patch"), EDIT)?;
            let args = ["apply", "--index", ".git/input.patch"];
            crash(root, &args, cut).map_err(|e| format!("{hash} {cut}: {e}"))?;
            assert!(index.exists(), "{hash} {cut}");
            assert_eq!(fs::read(&index)? == old, cut != "apply.index-published");
            let bytes = fs::read(root.join("hot/deep/file"))?;
            assert_eq!(
                bytes,
                if cut == "apply.journal-published" {
                    b"old\n"
                } else {
                    b"new\n"
                }
            );
            candidate(root, &args)?;
            check_partial(root)?;
            let partial = fs::read(&index)?;
            // Materialize the tree objects without refreshing the index so
            // the lock cut in the next subprocess targets the cache refresh.
            let actual = candidate(root, &["write-tree", "--missing-ok"])?;
            // Rebuild from worktree bytes with no inherited TREE records.
            let fresh = root.join(".git/fresh-index");
            let oracle = |args: &[&str]| -> Result<Vec<u8>> {
                let out = git_command(root)
                    .env("GIT_INDEX_FILE", &fresh)
                    .args(args)
                    .output()?;
                assert!(out.status.success(), "{args:?} {out:?}");
                Ok(out.stdout)
            };
            oracle(&["add", "-A"])?;
            let expected = oracle(&["write-tree"])?;
            assert_eq!(actual, expected);
            assert_eq!(fs::read(&index)?, partial);
            crash(root, &["write-tree"], refresh).map_err(|e| format!("{hash} {refresh}: {e}"))?;
            assert!(index.exists(), "{hash} {refresh}");
            assert_eq!(
                fs::read(&index)? == partial,
                refresh == "lock.before-rename"
            );
            assert_eq!(candidate(root, &["write-tree"])?, expected);
            assert_eq!(git(root, &["write-tree"])?.stdout, expected);
            let output = crate::checkout_index_refs_geometric::native(root)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
                .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
                .args(["commit", "-qm", "recovered"])
                .output()?;
            assert!(output.status.success(), "{output:?}");
            let commit = git_command(root)
                .args([
                    "commit-tree",
                    std::str::from_utf8(&expected)?.trim(),
                    "-p",
                    "HEAD^",
                    "-m",
                    "recovered",
                ])
                .output()?;
            assert!(commit.status.success(), "{commit:?}");
            assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, commit.stdout);
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn v3_intent_rows_stay_out_of_the_tree_and_unmerged_rows_block_it() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        let expected = git(root, &["rev-parse", "HEAD^{tree}"])?.stdout;
        fs::write(root.join("hot/intent"), b"future\n")?;
        git(root, &["add", "-N", "hot/intent"])?;
        let index = root.join(".git/index");
        let before = fs::read(&index)?;
        assert_eq!(before[7], 3);
        assert_eq!(candidate(root, &["write-tree"])?, expected);
        assert_eq!(fs::read(&index)?, before);
        // Unmerged rows below an otherwise valid root must block publication.
        let id = String::from_utf8(git(root, &["rev-parse", "HEAD:src/old"])?.stdout)?;
        let conflict = format!(
            "0 {}\tsrc/old\n100644 {} 2\tsrc/old\n",
            "0".repeat(id.trim().len()),
            id.trim()
        );
        let out = crate::wave6_support::pipe(
            git_command(root).args(["update-index", "--index-info"]),
            conflict.as_bytes(),
        )?;
        assert!(out.status.success(), "{out:?}");
        let unmerged = fs::read(&index)?;
        assert!(!rgit(root, &["write-tree"])?.status.success());
        assert_eq!(fs::read(&index)?, unmerged);
    }
    Ok(())
}

#[test]
fn three_way_conflict_invalidates_ancestors_and_keeps_siblings() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let oracle = init(hash)?;
        let root = dir.path();
        for root in [root, oracle.path()] {
            // This case needs the normal text driver, not union.
            fs::remove_file(root.join("hot/.gitattributes"))?;
            commit(root)?;
            let file = root.join("hot/deep/file");
            fs::write(&file, b"theirs\n")?;
            fs::write(
                root.join(".git/theirs.patch"),
                git(root, &["diff", "--full-index"])?.stdout,
            )?;
            fs::write(&file, b"ours\n")?;
            commit(root)?;
        }
        let args = ["apply", "--3way", "--index", ".git/theirs.patch"];
        let expected = git_command(oracle.path()).args(args).output()?;
        assert_eq!(expected.status.code(), Some(1), "{expected:?}");
        let out = rgit(root, &args)?;
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        check_partial(root)?;
        let stages = ["ls-files", "-u", "-z"];
        let wanted = git(oracle.path(), &stages)?.stdout;
        assert_eq!(wanted.iter().filter(|&&b| b == 0).count(), 3);
        assert_eq!(git(root, &stages)?.stdout, wanted);
        assert!(!rgit(root, &["write-tree"])?.status.success());
    }
    Ok(())
}

#[test]
fn most_specific_directory_move_wins_below_a_triggered_parent() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        git(root, &["config", "merge.directoryRenames", "true"])?;
        fs::create_dir_all(root.join("src/sub"))?;
        for path in ["src/a", "src/b", "src/sub/c"] {
            fs::write(root.join(path), path)?;
        }
        commit(root)?;
        git(root, &["switch", "-qc", "moved"])?;
        fs::create_dir(root.join("dst"))?;
        fs::create_dir(root.join("other"))?;
        git(root, &["mv", "src/a", "src/b", "dst"])?;
        git(root, &["mv", "src/sub/c", "other/c"])?;
        commit(root)?;
        git(root, &["switch", "-qc", "added", "main"])?;
        fs::create_dir_all(root.join("src/sub/newdir"))?;
        fs::write(root.join("src/direct"), "direct")?;
        fs::write(root.join("src/sub/newdir/file"), "nested")?;
        commit(root)?;
        for (a, b) in [("moved", "added"), ("added", "moved")] {
            let args = ["merge-tree", "--write-tree", a, b];
            let tree = candidate(root, &args)?;
            let tree = std::str::from_utf8(tree.trim_ascii())?;
            let names = git(root, &["ls-tree", "-r", "--name-only", tree])?.stdout;
            assert_eq!(
                String::from_utf8(names)?,
                "dst/a\ndst/b\ndst/direct\nother/c\nother/newdir/file\n"
            );
            assert_eq!(git(root, &args)?.stdout.trim_ascii(), tree.as_bytes());
        }
    }
    Ok(())
}
