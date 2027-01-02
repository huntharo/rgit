//! Core unit/integration coverage for symlink (`120000`) blame, type-change
//! boundaries, directory/gitlink rejection, and anchored worktree reads
//! (PWR-1010).
use std::{fs, io::Write as _, path::Path, process::Command};

use rgit_core::{
    BStr, Error, Repository,
    blame::{BlameOptions, Contents},
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut cmd = Command::new("git");
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }
    let out = cmd
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("missing-global"))
        .env("GIT_AUTHOR_NAME", "Core Tester")
        .env("GIT_AUTHOR_EMAIL", "core@example.invalid")
        .env("GIT_COMMITTER_NAME", "Core Tester")
        .env("GIT_COMMITTER_EMAIL", "core@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .args(args)
        .output()?;
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn fast_import(root: &Path, stream: &[u8]) -> Result {
    let mut cmd = Command::new("git");
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }
    let mut child = cmd
        .current_dir(root)
        .args(["fast-import", "--quiet"])
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stream)?;
    }
    assert!(child.wait()?.success());
    Ok(())
}

#[test]
fn core_blame_handles_committed_symlinks_and_rejects_dirs_and_gitlinks() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &[
                "init",
                "--bare",
                "-q",
                "-b",
                "main",
                &format!("--object-format={hash}"),
            ],
        )?;

        let sub = tempfile::tempdir()?;
        git(
            sub.path(),
            &[
                "init",
                "-q",
                "-b",
                "main",
                &format!("--object-format={hash}"),
            ],
        )?;
        fs::write(sub.path().join("a"), b"a\n")?;
        git(sub.path(), &["add", "a"])?;
        git(sub.path(), &["commit", "-qm", "sub"])?;
        let sub_oid = String::from_utf8(git(sub.path(), &["rev-parse", "HEAD"])?)?
            .trim()
            .to_owned();

        let stream = format!(
            "commit refs/heads/main\nmark :1\n\
             author A <a@x.invalid> 1700000000 +0000\n\
             committer C <c@x.invalid> 1700000000 +0000\n\
             data 2\nc1\n\
             M 120000 inline AGENTS.md\ndata 6\nREADME\n\
             M 100644 inline dir/f\ndata 2\nx\n\
             M 160000 {sub_oid} mod\n\
             \n\
             commit refs/heads/main\nmark :2\n\
             author A <a@x.invalid> 1700000060 +0000\n\
             committer C <c@x.invalid> 1700000060 +0000\n\
             data 2\nc2\nfrom :1\n\
             M 100644 inline AGENTS.md\ndata 6\nREADME\n"
        );
        fast_import(root, stream.as_bytes())?;

        let repo = Repository::discover_history(root)?;
        let c1 = repo.blame(Some(BStr::new(b"main~1")), b"AGENTS.md", Some(1..=30))?;
        assert_eq!(c1.lines.len(), 1);
        assert_eq!(c1.lines[0].text, b"README");
        assert!(c1.origins[c1.lines[0].origin].boundary);

        // Regular file replacing symlink with identical bytes stops at c2 (no previous).
        let c2 = repo.blame(Some(BStr::new(b"main")), b"AGENTS.md", None)?;
        assert_eq!(c2.lines.len(), 1);
        assert_eq!(c2.lines[0].text, b"README");
        assert!(!c2.origins[c2.lines[0].origin].boundary);
        assert!(c2.origins[c2.lines[0].origin].previous.is_none());

        // Directories and gitlinks remain refused.
        for non_blameable in [b"dir".as_slice(), b"mod".as_slice()] {
            let err = repo
                .blame(Some(BStr::new(b"main")), non_blameable, None)
                .err()
                .ok_or("expected error for non-blameable entry")?;
            assert!(
                matches!(err, Error::UnsupportedCapability(_)),
                "unexpected error for {}: {err:?}",
                String::from_utf8_lossy(non_blameable)
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn core_blame_worktree_symlink_reads_link_bytes_and_refuses_symlinked_parent() -> Result {
    use std::os::unix::fs::symlink;

    let outside = tempfile::tempdir()?;
    let outside_file = outside.path().join("outside.txt");
    fs::write(&outside_file, b"OUTSIDE_CONTENT\n")?;

    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    symlink(&outside_file, root.join("link"))?;
    fs::create_dir_all(root.join("real_dir"))?;
    fs::write(root.join("real_dir/f.txt"), b"hello\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "c1"])?;

    let repo = Repository::discover(root)?;
    let blame = repo.blame_with_options(None, b"link", &BlameOptions::default())?;
    assert_eq!(blame.lines.len(), 1);
    assert_eq!(
        blame.lines[0].text,
        outside_file.as_os_str().as_encoded_bytes()
    );
    assert!(blame.origins[blame.lines[0].origin].commit.is_some());

    // Replacing a tracked parent directory with a symlink must be refused by anchored fsx.
    fs::remove_dir_all(root.join("real_dir"))?;
    symlink(outside.path(), root.join("real_dir"))?;
    assert!(repo.blame(None, b"real_dir/f.txt", None).is_err());
    Ok(())
}

#[test]
fn core_blame_contents_propagates_corrupt_index_error() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    let stream = b"commit refs/heads/main\nmark :1\n\
                   author A <a@x.invalid> 1700000000 +0000\n\
                   committer C <c@x.invalid> 1700000000 +0000\n\
                   data 2\nc1\n\
                   M 120000 inline link\ndata 6\nREADME\n";
    fast_import(root, stream)?;
    // Corrupt `.git/index` and ensure `--contents` surfaces the error instead
    // of silently falling back to `FileKind::Regular`.
    fs::write(root.join(".git/index"), b"CORRUPT_INDEX_BYTES")?;
    let repo = Repository::discover(root)?;
    let options = BlameOptions {
        contents: Some(Contents {
            data: b"README".to_vec(),
            label: b"standard input".to_vec(),
        }),
        ..BlameOptions::default()
    };
    assert!(
        repo.blame_with_options(Some(BStr::new(b"HEAD")), b"link", &options)
            .is_err(),
        "corrupt index must propagate error during blame --contents"
    );
    Ok(())
}

#[test]
fn core_blame_missing_paths_and_unsafe_paths_are_classified_cleanly() -> Result {
    let missing = b"third_party/sqlite/amalgamation/sqlite3.c";
    for (hash, ref_format) in [("sha1", "files"), ("sha256", "reftable")] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &[
                "init",
                "-q",
                "-b",
                "main",
                &format!("--object-format={hash}"),
                &format!("--ref-format={ref_format}"),
            ],
        )?;
        fs::create_dir_all(root.join("sub"))?;
        fs::write(root.join("a.txt"), b"v1\n")?;
        fs::write(root.join("sub/b.txt"), b"b1\n")?;
        fs::write(root.join("del_wt.txt"), b"del\n")?;
        fs::write(root.join("dir_wt.txt"), b"dir\n")?;
        fs::write(root.join("rm_cached_clean.txt"), b"cached_clean\n")?;
        fs::write(root.join("rm_cached_dirty.txt"), b"cached_dirty\n")?;
        fs::write(root.join("rm_both.txt"), b"rm_both\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "c1"])?;

        fs::write(root.join("a.txt"), b"v2\n")?;
        git(root, &["commit", "-qam", "c2"])?;

        fs::write(root.join("untracked.txt"), b"untracked\n")?;
        fs::remove_file(root.join("del_wt.txt"))?;
        fs::remove_file(root.join("dir_wt.txt"))?;
        fs::create_dir(root.join("dir_wt.txt"))?;
        git(root, &["rm", "--cached", "-q", "rm_cached_clean.txt"])?;
        git(root, &["rm", "--cached", "-q", "rm_cached_dirty.txt"])?;
        fs::write(root.join("rm_cached_dirty.txt"), b"dirty_now\n")?;
        git(root, &["rm", "-q", "rm_both.txt"])?;

        let repo = Repository::discover_history(root)?;

        // Missing paths report Error::MissingPath with exact C Git prose, never InvalidPath.
        type MissingCase<'a> = (Option<&'a [u8]>, &'a [u8], BlameOptions, &'a [u8]);
        let cases: Vec<MissingCase<'_>> = vec![
            (None, missing, BlameOptions::default(), b"HEAD"),
            (Some(b"HEAD"), missing, BlameOptions::default(), b"HEAD"),
            (Some(b"HEAD~1"), missing, BlameOptions::default(), b"HEAD~1"),
            (
                Some(b"HEAD~1..HEAD"),
                missing,
                BlameOptions::default(),
                b"HEAD",
            ),
            (
                Some(b"HEAD~1..HEAD"),
                missing,
                BlameOptions {
                    reverse: true,
                    ..BlameOptions::default()
                },
                b"HEAD~1",
            ),
            (
                None,
                missing,
                BlameOptions {
                    contents: Some(Contents {
                        data: b"x\n".to_vec(),
                        label: b"standard input".to_vec(),
                    }),
                    ..BlameOptions::default()
                },
                b"HEAD",
            ),
            (None, b"untracked.txt", BlameOptions::default(), b"HEAD"),
            (None, b"sub", BlameOptions::default(), b"HEAD"),
            (None, b"sub/", BlameOptions::default(), b"HEAD"),
            (Some(b"HEAD"), b"sub/", BlameOptions::default(), b"HEAD"),
        ];
        for (rev, path, opts, want_rev) in cases {
            let err = repo
                .blame_with_options(rev.map(BStr::new), path, &opts)
                .err()
                .ok_or("expected missing-path error")?;
            assert!(
                matches!(
                    &err,
                    Error::MissingPath {
                        path: got_path,
                        revision: got_rev,
                    } if got_path.as_slice() == path && got_rev.as_slice() == want_rev
                ),
                "unexpected error for {hash}/{ref_format} rev={:?} path={}: {err:?}",
                rev.map(BStr::new),
                BStr::new(path),
            );
            assert_eq!(
                err.to_string(),
                format!(
                    "no such path '{}' in {}",
                    BStr::new(path),
                    BStr::new(want_rev)
                )
            );
        }

        // Deleted worktree files report MissingWorktreePath, not InvalidPath.
        for deleted in [b"del_wt.txt".as_slice(), b"rm_both.txt".as_slice()] {
            let err = repo
                .blame(None, deleted, None)
                .err()
                .ok_or("expected missing worktree error")?;
            assert!(
                matches!(&err, Error::MissingWorktreePath(p) if p.as_slice() == deleted),
                "unexpected error for {}: {err:?}",
                BStr::new(deleted)
            );
            assert_eq!(
                err.to_string(),
                format!(
                    "Cannot lstat '{}': No such file or directory",
                    BStr::new(deleted)
                )
            );
        }

        // Tracked file replaced by directory reports UnsupportedCapability, not InvalidPath.
        let dir_err = repo
            .blame(None, b"dir_wt.txt", None)
            .err()
            .ok_or("expected unsupported file type error")?;
        assert!(
            matches!(dir_err, Error::UnsupportedCapability(_)),
            "unexpected error for dir_wt.txt: {dir_err:?}"
        );

        // `git rm --cached` files still on disk blame cleanly against HEAD.
        let clean = repo.blame(None, b"rm_cached_clean.txt", None)?;
        assert_eq!(clean.lines.len(), 1);
        assert!(clean.origins[clean.lines[0].origin].commit.is_some());
        let dirty = repo.blame(None, b"rm_cached_dirty.txt", None)?;
        assert_eq!(dirty.lines.len(), 1);
        assert!(dirty.origins[dirty.lines[0].origin].commit.is_none());
        assert_eq!(dirty.lines[0].text, b"dirty_now\n");

        // Unsafe / traversal / .git paths ALWAYS fail with Error::InvalidPath.
        for bad in [
            b"../outside".as_slice(),
            b"sub/../../outside".as_slice(),
            b"a/../b".as_slice(),
            b".git/config".as_slice(),
            b".GIT/config".as_slice(),
            b"sub/.git/config".as_slice(),
            b".git/".as_slice(),
            b"a\0b".as_slice(),
            b"".as_slice(),
            b".".as_slice(),
            b"..".as_slice(),
            b"sub//a".as_slice(),
        ] {
            for rev in [None, Some(BStr::new(b"HEAD"))] {
                let err = repo
                    .blame(rev, bad, None)
                    .err()
                    .ok_or("expected InvalidPath")?;
                assert!(
                    matches!(err, Error::InvalidPath(_)),
                    "unsafe path {:?} (rev={rev:?}) must fail with InvalidPath, got {err:?}",
                    BStr::new(bad),
                );
            }
        }
    }
    Ok(())
}

#[test]
fn core_blame_missing_path_scales_independently_of_history_depth() -> Result {
    use rgit_core::store::{hotpath_counters, reset_hotpath_counters};

    let missing = b"third_party/sqlite/amalgamation/sqlite3.c";
    for depth in [16usize, 32, 64] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;
        let mut stream = String::new();
        for i in 0..depth {
            let parent = if i == 0 {
                String::new()
            } else {
                format!("from :{i}\n")
            };
            stream.push_str(&format!(
                "commit refs/heads/main\nmark :{}\n\
                 author A <a@x.invalid> {} +0000\n\
                 committer C <c@x.invalid> {} +0000\n\
                 data 2\nc1\n{parent}\
                 M 100644 inline third_party/other/f.txt\ndata 2\nx\n\n",
                i + 1,
                1_700_000_000 + i * 60,
                1_700_000_000 + i * 60,
            ));
        }
        fast_import(root, stream.as_bytes())?;
        git(root, &["checkout", "-f", "-q", "main"])?;
        git(root, &["repack", "-adq"])?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;
        // Corrupt the commit-graph file (mode 0444 from C Git): missing-path
        // lookup must fail fast from index/HEAD tree without opening or
        // verifying the commit-graph or walking packed ancestor commits.
        let graph = root.join(".git/objects/info/commit-graph");
        fs::remove_file(&graph)?;
        fs::write(&graph, b"BROKEN")?;

        let repo = Repository::discover_history(root)?;
        for (rev, opts) in [
            (None, BlameOptions::default()),
            (Some(BStr::new(b"HEAD")), BlameOptions::default()),
            (
                Some(BStr::new(b"HEAD")),
                BlameOptions {
                    copies: Some((1, rgit_core::blame::DEFAULT_COPY_SCORE)),
                    ..BlameOptions::default()
                },
            ),
        ] {
            reset_hotpath_counters();
            let err = repo
                .blame_with_options(rev, missing, &opts)
                .err()
                .ok_or("expected missing-path error")?;
            let work = hotpath_counters();
            assert!(
                matches!(
                    &err,
                    Error::MissingPath { path, revision }
                        if path == missing && revision == b"HEAD"
                ),
                "depth={depth} rev={rev:?} copies={:?}: {err:?}",
                opts.copies
            );
            // Nonzero baseline + constant O(path depth) bound across depth=16,32,64.
            assert_eq!(
                work.inspection_commit_reads, 1,
                "depth={depth} rev={rev:?} copies={:?} should read HEAD commit once, got {work:?}",
                opts.copies
            );
            assert!(
                work.inspection_tree_reads >= 1
                    && work.inspection_tree_reads <= 2
                    && work.inspection_blob_reads == 0
                    && work.odb_commit_reads == 0
                    && work.odb_tree_reads == 0
                    && work.odb_blob_reads == 0,
                "depth={depth} rev={rev:?} copies={:?} should do O(path depth) tree reads, got {work:?}",
                opts.copies
            );
        }

        // Trailing-slash range (forward and --reverse) must reject immediately
        // after resolving range endpoints without walking all `depth` commits.
        git(root, &["branch", "base", &format!("HEAD~{}", depth - 1)])?;
        let repo = Repository::discover_history(root)?;
        for (reverse, want_rev) in [(false, "HEAD"), (true, "base")] {
            reset_hotpath_counters();
            let err = repo
                .blame_with_options(
                    Some(BStr::new(b"base..HEAD")),
                    b"third_party/",
                    &BlameOptions {
                        reverse,
                        ..BlameOptions::default()
                    },
                )
                .err()
                .ok_or("expected missing-path error for trailing-slash range")?;
            let work = hotpath_counters();
            assert!(
                matches!(
                    &err,
                    Error::MissingPath { path, revision }
                        if path == b"third_party/" && revision == want_rev.as_bytes()
                ),
                "depth={depth} reverse={reverse}: {err:?}"
            );
            // Constant O(1) endpoint resolution across depth=16,32,64 (never walks history).
            assert!(
                work.odb_commit_reads + work.inspection_commit_reads <= 2
                    && work.odb_tree_reads == 0
                    && work.inspection_tree_reads == 0
                    && work.odb_blob_reads == 0
                    && work.inspection_blob_reads == 0,
                "depth={depth} reverse={reverse} trailing-slash range should not build history walk, got {work:?}"
            );
        }
    }

    // Scale tracked index size N = 100, 200, 400 and verify O(log N) binary
    // search probes (not linear scan) plus O(1) ODB reads when top dir absent.
    for count in [100usize, 200, 400] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;
        let mut stream = String::from(
            "commit refs/heads/main\nmark :1\n\
             author A <a@x.invalid> 1700000000 +0000\n\
             committer C <c@x.invalid> 1700000000 +0000\n\
             data 2\nc1\n",
        );
        for i in 0..count {
            stream.push_str(&format!(
                "M 100644 inline pkg_{:02}/file_{:04}.txt\ndata 2\nx\n",
                i % 10,
                i
            ));
        }
        stream.push('\n');
        fast_import(root, stream.as_bytes())?;
        git(root, &["checkout", "-f", "-q", "main"])?;
        let repo = Repository::discover_history(root)?;
        reset_hotpath_counters();
        let err = repo
            .blame(None, missing, None)
            .err()
            .ok_or("expected missing-path error")?;
        let work = hotpath_counters();
        assert!(matches!(err, Error::MissingPath { .. }));
        let max_probes = (count.ilog2() as usize) + 3;
        assert!(
            work.index_lookup_probes > 0 && work.index_lookup_probes <= max_probes,
            "index_size={count}: expected O(log N) index probes (1..={max_probes}), got {work:?}"
        );
        assert_eq!(
            work.inspection_commit_reads, 1,
            "index_size={count}: expected single HEAD commit read, got {work:?}"
        );
        assert!(
            work.inspection_tree_reads == 1 && work.inspection_blob_reads == 0,
            "index_size={count}: expected single root tree read, got {work:?}"
        );
    }

    for depth in [2usize, 4, 8] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"])?;
        let prefix: String = (0..depth).map(|i| format!("d{i}/")).collect();
        let existing = format!("{prefix}present.txt");
        let absent_leaf = format!("{prefix}missing.c");
        let absent_top = format!("nope/{prefix}missing.c");
        let stream = format!(
            "commit refs/heads/main\nmark :1\n\
             author A <a@x.invalid> 1700000000 +0000\n\
             committer C <c@x.invalid> 1700000000 +0000\n\
             data 2\nc1\n\
             M 100644 inline {existing}\ndata 2\nx\n\n"
        );
        fast_import(root, stream.as_bytes())?;
        git(root, &["checkout", "-f", "-q", "main"])?;
        let repo = Repository::discover_history(root)?;

        reset_hotpath_counters();
        assert!(matches!(
            repo.blame(None, absent_top.as_bytes(), None),
            Err(Error::MissingPath { .. })
        ));
        let top_work = hotpath_counters();
        assert_eq!(
            top_work.blame_tree_scans, 1,
            "depth={depth} missing top dir should scan only root tree, got {top_work:?}"
        );
        assert_eq!(top_work.inspection_tree_reads, 1);
        assert_eq!(top_work.inspection_blob_reads, 0);

        reset_hotpath_counters();
        assert!(matches!(
            repo.blame(None, absent_leaf.as_bytes(), None),
            Err(Error::MissingPath { .. })
        ));
        let leaf_work = hotpath_counters();
        assert_eq!(
            leaf_work.blame_tree_scans,
            depth + 1,
            "depth={depth} missing leaf should scan exactly depth+1 trees, got {leaf_work:?}"
        );
        assert_eq!(leaf_work.inspection_tree_reads, depth + 1);
        assert_eq!(leaf_work.inspection_blob_reads, 0);
    }
    Ok(())
}
