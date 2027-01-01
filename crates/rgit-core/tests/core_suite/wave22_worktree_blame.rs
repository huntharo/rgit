//! Wave 22 Lane 2 deterministic work-count, scaling, and dual-hash parity tests
//! covering `status -uno`, partial cache-tree `diff --cached`, cold `write-tree`,
//! fast stat-verified `sparse-checkout`, sparse-index `diff`, and `blame`.

use std::{
    fs,
    path::Path,
    process::Command,
    time::{Duration, SystemTime},
};

use rgit_core::{
    BStr, Repository, StatusOptions, UntrackedMode,
    blame::BlameOptions,
    diff_options::DiffAlgorithm,
    store::{hotpath_counters, reset_hotpath_counters},
    write::{SparseAction, SparseOptions},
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
        .env("GIT_AUTHOR_NAME", "Wave22 Test")
        .env("GIT_AUTHOR_EMAIL", "wave22@example.invalid")
        .env("GIT_COMMITTER_NAME", "Wave22 Test")
        .env("GIT_COMMITTER_EMAIL", "wave22@example.invalid")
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

fn age_index(root: &Path) -> Result {
    fs::File::options()
        .write(true)
        .open(root.join(".git/index"))?
        .set_modified(SystemTime::now() + Duration::from_secs(5))?;
    Ok(())
}

#[test]
fn status_uno_no_ahead_behind_skips_graph_walk_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        init_repo(root, hash)?;
        fs::write(root.join("tracked.txt"), "base\n")?;
        git_in(root, &["add", "."])?;
        git_in(root, &["commit", "-qm", "base"])?;
        git_in(root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
        git_in(
            root,
            &[
                "config",
                "remote.origin.fetch",
                "+refs/heads/*:refs/remotes/origin/*",
            ],
        )?;
        git_in(root, &["config", "branch.main.remote", "origin"])?;
        git_in(root, &["config", "branch.main.merge", "refs/heads/main"])?;
        // Advance main by 12 commits so main is ahead of origin/main.
        for i in 0..12 {
            fs::write(root.join("tracked.txt"), format!("v{i}\n"))?;
            git_in(root, &["commit", "-qam", &format!("c{i}")])?;
        }
        fs::write(root.join("untracked.txt"), "ignored by -uno\n")?;
        age_index(root)?;

        let repo = Repository::discover(root)?;
        reset_hotpath_counters();
        let skipped = repo.status_report(StatusOptions {
            untracked: UntrackedMode::None,
            branch: true,
            no_ahead_behind: true,
            ..Default::default()
        })?;
        let counts_no_ab = hotpath_counters();
        assert!(skipped.untracked.is_empty());
        assert!(skipped.tracked.is_empty());
        assert_eq!(
            skipped.branch.as_ref().and_then(|b| b.ahead_behind),
            Some((1, 1)),
            "{hash}: --no-ahead-behind reports diverged sentinel without graph walk"
        );
        assert_eq!(
            counts_no_ab.graph_visited_nodes, 0,
            "{hash}: --no-ahead-behind must not walk commit graph"
        );

        let full = repo.status_report(StatusOptions {
            untracked: UntrackedMode::None,
            branch: true,
            no_ahead_behind: false,
            ..Default::default()
        })?;
        assert!(full.untracked.is_empty());
        assert!(full.tracked.is_empty());
        assert_eq!(
            full.branch.as_ref().and_then(|b| b.ahead_behind),
            Some((12, 0)),
            "{hash}: full ahead-behind matches exact divergence"
        );

        // When HEAD == upstream, --no-ahead-behind reports (0, 0).
        git_in(root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
        let repo = Repository::discover(root)?;
        let equal = repo.status_report(StatusOptions {
            untracked: UntrackedMode::None,
            branch: true,
            no_ahead_behind: true,
            ..Default::default()
        })?;
        assert_eq!(
            equal.branch.as_ref().and_then(|b| b.ahead_behind),
            Some((0, 0))
        );
    }
    Ok(())
}

#[test]
fn cached_diff_repairs_partial_cache_tree_in_o1_odb_reads() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut tree_reads = Vec::new();
        for dirs in [16usize, 64] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            init_repo(root, hash)?;
            for d in 0..dirs {
                let sub = root.join(format!("d{d:03}/nested"));
                fs::create_dir_all(&sub)?;
                for f in 0..6 {
                    fs::write(sub.join(format!("f{f}.txt")), format!("d{d}-f{f}\n"))?;
                }
            }
            git_in(root, &["add", "."])?;
            git_in(root, &["commit", "-qm", "init"])?;
            git_in(root, &["repack", "-adq"])?;
            // Modifying one deep file and running `git add` invalidates root
            // and ancestor TREE nodes while leaving sibling subtrees valid.
            fs::write(root.join("d000/nested/f0.txt"), "edited\n")?;
            git_in(root, &["add", "d000/nested/f0.txt"])?;

            let repo = Repository::discover(root)?;
            reset_hotpath_counters();
            let entries = repo.diff_entries(true)?;
            let counts = hotpath_counters();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].path, b"d000/nested/f0.txt");
            assert_eq!(entries[0].code, b'M');
            tree_reads.push(counts.odb_tree_reads);
        }
        // Only root + d000 + d000/nested are read from ODB regardless of total dirs.
        assert_eq!(
            tree_reads[0], tree_reads[1],
            "{hash}: partial cache-tree repair must keep ODB tree reads O(depth), got {tree_reads:?}"
        );
        assert!(
            tree_reads[1] <= 4,
            "{hash}: expected <= 4 ODB tree reads, got {tree_reads:?}"
        );
    }
    Ok(())
}

#[test]
fn write_tree_cold_scales_linearly_and_populates_tree_cache() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut hashes = Vec::new();
        for dirs in [20usize, 80] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            init_repo(root, hash)?;
            for d in 0..dirs {
                let sub = root.join(format!("p{d:03}"));
                fs::create_dir(&sub)?;
                for f in 0..5 {
                    fs::write(sub.join(format!("file{f}.txt")), format!("v {d} {f}\n"))?;
                }
            }
            git_in(root, &["add", "."])?;
            git_in(root, &["commit", "-qm", "base"])?;
            git_in(root, &["repack", "-adq"])?;
            let rows = git_in(root, &["ls-files", "--stage", "-z"])?;
            fs::remove_file(root.join(".git/index"))?;
            let mut child = Command::new("git")
                .current_dir(root)
                .args(["update-index", "-z", "--index-info"])
                .stdin(std::process::Stdio::piped())
                .spawn()?;
            if let Some(mut stdin) = child.stdin.take() {
                std::io::Write::write_all(&mut stdin, &rows)?;
            }
            assert!(child.wait()?.success());

            let expected = String::from_utf8(git_in(root, &["rev-parse", "HEAD^{tree}"])?)?
                .trim()
                .to_string();

            let repo = Repository::discover(root)?;
            reset_hotpath_counters();
            let got = repo.write_tree(false, None)?;
            let cold = hotpath_counters();
            assert_eq!(
                got.to_string(),
                expected,
                "{hash}: cold write-tree OID mismatch"
            );
            assert_eq!(
                cold.tree_hashes,
                dirs + 1,
                "{hash}: expected exact dirs+1 tree hashes on cold index"
            );
            hashes.push(cold.tree_hashes);

            // Second write-tree uses the refreshed TREE extension with zero hashing.
            reset_hotpath_counters();
            let warm = repo.write_tree(false, None)?;
            let warm_counts = hotpath_counters();
            assert_eq!(warm, got);
            assert_eq!(
                warm_counts.tree_hashes, 0,
                "{hash}: warm write-tree must reuse populated cache-tree"
            );
        }
        assert!(hashes[1] <= hashes[0] * 4, "{hash}: scaling {hashes:?}");
    }
    Ok(())
}

#[test]
fn sparse_checkout_fast_clean_removal_and_dirty_refusal_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init_repo(root, hash)?;
        fs::write(root.join("README.md"), "root\n")?;
        for d in 0..12 {
            let sub = root.join(format!("d{d:02}"));
            fs::create_dir(&sub)?;
            for f in 0..5 {
                fs::write(sub.join(format!("f{f}.txt")), format!("content {d} {f}\n"))?;
            }
        }
        git_in(root, &["add", "."])?;
        git_in(root, &["commit", "-qm", "base"])?;
        git_in(root, &["repack", "-adq"])?;
        age_index(root)?;

        // Cone + sparse-index set: clean out-of-cone files removed, empty dirs pruned.
        let repo = Repository::discover(root)?;
        repo.sparse_checkout_with_options(
            SparseAction::Set(Some(true), &[b"d00".to_vec()]),
            SparseOptions {
                sparse_index: Some(true),
                skip_checks: false,
            },
        )?;
        assert!(root.join("README.md").exists());
        assert!(root.join("d00/f0.txt").exists());
        assert!(!root.join("d01").exists());
        assert!(!root.join("d11").exists());

        // Sparse-index worktree diff via read_sparse_visible_at reports clean.
        let repo = Repository::discover(root)?;
        let entries = repo.diff_entries(false)?;
        assert!(entries.is_empty(), "{hash}: clean sparse diff expected");

        // Disable, dirty an out-of-cone file, and verify sparse-checkout set refuses.
        repo.sparse_checkout(SparseAction::Disable)?;
        assert!(root.join("d05/f2.txt").exists());
        age_index(root)?;
        fs::write(root.join("d05/f2.txt"), "dirty local edit\n")?;
        let repo = Repository::discover(root)?;
        let err = repo.sparse_checkout_with_options(
            SparseAction::Set(Some(true), &[b"d00".to_vec()]),
            SparseOptions {
                sparse_index: Some(true),
                skip_checks: false,
            },
        );
        assert!(
            err.is_err(),
            "{hash}: dirty out-of-cone file must be refused"
        );
        assert_eq!(
            fs::read_to_string(root.join("d05/f2.txt"))?,
            "dirty local edit\n",
            "{hash}: dirty file content must remain intact after refusal"
        );
    }
    Ok(())
}

#[test]
fn sparse_checkout_untracked_subdir_gitattributes_falls_back_and_refuses_filter() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init_repo(root, hash)?;
        fs::create_dir_all(root.join("keep"))?;
        fs::create_dir_all(root.join("dropdir/sub"))?;
        fs::write(root.join("keep/a.txt"), "keep\n")?;
        fs::write(root.join("dropdir/sub/f.bin"), "payload\n")?;
        git_in(root, &["add", "."])?;
        git_in(root, &["commit", "-qm", "seed"])?;
        age_index(root)?;

        // Write an UNTRACKED subdirectory `.gitattributes` declaring an unsupported
        // external filter. Non-macOS fast stat removals must detect it and fail closed.
        fs::write(
            root.join("dropdir/sub/.gitattributes"),
            "*.bin filter=lfs\n",
        )?;
        let repo = Repository::discover(root)?;
        let err = repo.sparse_checkout_with_options(
            SparseAction::Set(Some(true), &[b"keep".to_vec()]),
            SparseOptions {
                sparse_index: Some(true),
                skip_checks: false,
            },
        );
        assert!(
            err.is_err(),
            "{hash}: untracked subdirectory .gitattributes with external filter must fail closed"
        );
        assert_eq!(
            fs::read_to_string(root.join("dropdir/sub/f.bin"))?,
            "payload\n",
            "{hash}: file under untracked .gitattributes must remain intact after refusal"
        );
    }
    Ok(())
}

#[test]
fn blame_zero_overlap_and_compaction_matches_c_git_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init_repo(root, hash)?;
        let mut lines: Vec<String> = (0..90)
            .map(|i| {
                if i % 7 == 0 {
                    "}\n".to_string()
                } else {
                    format!("line_{i:03}_base\n")
                }
            })
            .collect();
        fs::write(root.join("target.txt"), lines.concat())?;
        git_in(root, &["add", "target.txt"])?;
        git_in(root, &["commit", "-qm", "c0"])?;

        // 70 commits alternating top/bottom edits plus blank/separator insertions
        // so both zero-overlap bypass and hunk compaction are exercised.
        for step in 1..=70usize {
            if step % 3 == 0 {
                lines[2] = format!("top_edit_{step}\n");
            } else if step % 3 == 1 {
                lines[85] = format!("bot_edit_{step}\n");
            } else {
                lines.insert(45, format!("mid_{step}\n"));
                lines.remove(46);
            }
            fs::write(root.join("target.txt"), lines.concat())?;
            git_in(root, &["commit", "-qam", &format!("c{step}")])?;
        }
        git_in(root, &["repack", "-adq"])?;
        git_in(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;

        let repo = Repository::discover(root)?;
        for (alg, git_alg) in [
            (DiffAlgorithm::Myers, "myers"),
            (DiffAlgorithm::Minimal, "minimal"),
            (DiffAlgorithm::Patience, "patience"),
            (DiffAlgorithm::Histogram, "histogram"),
        ] {
            for range in [None, Some(1..=10), Some(80..=90)] {
                let mut git_args = vec![
                    "blame".to_string(),
                    "--porcelain".to_string(),
                    format!("--diff-algorithm={git_alg}"),
                ];
                if let Some(ref r) = range {
                    git_args.push(format!("-L{},{}", r.start(), r.end()));
                }
                git_args.push("target.txt".to_string());
                let arg_refs: Vec<&str> = git_args.iter().map(String::as_str).collect();
                let git_out = String::from_utf8(git_in(root, &arg_refs)?)?;
                let git_origins: Vec<String> = git_out
                    .lines()
                    .filter_map(|l| {
                        let mut parts = l.split_ascii_whitespace();
                        match (parts.next(), parts.next(), parts.next()) {
                            (Some(oid), Some(a), Some(b))
                                if (oid.len() == 40 || oid.len() == 64)
                                    && oid.bytes().all(|c| c.is_ascii_hexdigit())
                                    && a.parse::<usize>().is_ok()
                                    && b.parse::<usize>().is_ok() =>
                            {
                                Some(format!("{oid} {a} {b}"))
                            }
                            _ => None,
                        }
                    })
                    .collect();

                let blame = repo.blame_with_options(
                    Some(BStr::new(b"HEAD")),
                    b"target.txt",
                    &BlameOptions {
                        range: range.clone(),
                        diff_algorithm: alg,
                        ..Default::default()
                    },
                )?;
                let rgit_origins: Vec<String> = blame
                    .lines
                    .iter()
                    .map(|l| {
                        format!(
                            "{} {} {}",
                            blame.origins[l.origin].id, l.original, l.final_number
                        )
                    })
                    .collect();
                assert_eq!(
                    rgit_origins, git_origins,
                    "{hash} {git_alg} range={range:?}: blame origin parity mismatch"
                );
            }
        }
    }
    Ok(())
}
