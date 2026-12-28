//! Count work on the same changed paths while growing the cold subtrees.
use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, Repository, measure_status_perf,
    store::{hotpath_counters, reset_hotpath_counters},
};
use std::{io::Write, process::Stdio};

fn history(n: usize) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().ok_or("stdin")?;
    for (i, branch) in ["main", "left", "right"].into_iter().enumerate() {
        writeln!(
            input,
            "commit refs/heads/{branch}\nmark :{}\ncommitter A <a@a> 1700000000 +0000\ndata 1\nx",
            i + 1
        )?;
        if i == 0 {
            for path in ["hot/a", "hot/b"] {
                writeln!(input, "M 100644 inline {path}\ndata 4\nold\n")?;
            }
            for j in 0..n {
                writeln!(input, "M 100644 inline hot/cold/{j}/f\ndata 4\n{j:04}")?;
            }
        } else {
            let path = if i == 1 { "hot/a" } else { "hot/b" };
            writeln!(input, "from :1\nM 100644 inline {path}\ndata 4\nnew\n")?;
            for j in 0..n {
                writeln!(input, "M 100644 inline {branch}/{j}/new\ndata 4\n{j:04}")?;
            }
        }
        writeln!(input)?;
    }
    drop(input);
    assert!(child.wait()?.success());
    Ok(dir)
}

#[test]
fn merge_opens_only_diverging_directories() -> Result {
    for n in [8, 32, 128] {
        let dir = history(n)?;
        let root = dir.path();
        let repo = Repository::discover(root)?;
        reset_hotpath_counters();
        let (merged, counts) = measure_status_perf(|| {
            repo.merge_tree(
                BStr::new(b"left"),
                BStr::new(b"right"),
                Some(BStr::new(b"main")),
            )
        });
        let merged = merged?;
        assert!((6..=9).contains(&counts.tree_reads), "{n}: {counts:?}");
        let work = hotpath_counters();
        eprintln!(
            "siblings={n} trees={} built={}",
            counts.tree_reads, work.tree_builds
        );
        assert!(merged.conflicts.is_empty());
        assert!(
            work.odb_tree_reads <= 9 && work.tree_builds <= 2 && work.header_lookups <= 8,
            "{n}: {work:?}"
        );
        let oracle = git(root, &["merge-tree", "--write-tree", "left", "right"])?;
        assert_eq!(format!("{}\n", merged.id).as_bytes(), oracle.stdout);
    }
    Ok(())
}

#[test]
fn apply_and_write_tree_rehash_only_touched_ancestors() -> Result {
    use rgit_core::{patch_exchange::parse, write::ApplyTarget};

    for n in [8, 32, 128] {
        let dir = history(n)?;
        let root = dir.path();
        git(root, &["reset", "--hard", "main"])?;
        git(root, &["write-tree"])?;
        let patches = parse(
            b"diff --git a/hot/a b/hot/a\n--- a/hot/a\n+++ b/hot/a\n@@ -1 +1 @@\n-old\n+new\n",
            1,
            false,
        )?;
        reset_hotpath_counters();
        Repository::discover(root)?.apply_patches(&patches, ApplyTarget::Both, false)?;
        let staged = Repository::discover(root)?.write_tree(false, None)?;
        let work = hotpath_counters();
        eprintln!(
            "siblings={n} rehashed={} trees={}",
            work.tree_hashes, work.odb_tree_reads
        );
        assert_eq!(work.tree_hashes, 2, "{n}: {work:?}");
        assert!(
            work.odb_tree_reads <= 2 && work.header_lookups <= 4,
            "{n}: {work:?}"
        );
        reset_hotpath_counters();
        assert_eq!(Repository::discover(root)?.write_tree(false, None)?, staged);
        assert_eq!(hotpath_counters().tree_hashes, 0);
        // Drop the candidate's cache. Git must derive the same tree from rows alone.
        git(root, &["read-tree", "--empty"])?;
        git(root, &["add", "-A"])?;
        assert_eq!(
            git(root, &["write-tree"])?.stdout,
            format!("{staged}\n").as_bytes()
        );
    }
    Ok(())
}

#[test]
fn full_index_edits_reuse_the_checked_preimage() -> Result {
    use rgit_core::{patch_exchange::parse, write::ApplyTarget};
    let patches = parse(
        b"diff --git a/hot/a b/hot/a\n--- a/hot/a\n+++ b/hot/a\n@@ -1 +1 @@\n-old\n+new\n",
        1,
        false,
    )?;
    for n in [8, 32, 128] {
        for target in [ApplyTarget::Index, ApplyTarget::Both] {
            let dir = history(n)?;
            let root = dir.path();
            git(root, &["reset", "--hard", "main"])?;
            if matches!(target, ApplyTarget::Both) {
                git(root, &["write-tree"])?;
                git(root, &["update-index", "--force-untracked-cache"])?;
            } else {
                std::fs::remove_file(root.join(".git/index"))?;
                git(root, &["add", "-A"])?;
            }
            let bytes = std::fs::read(root.join(".git/index"))?;
            let extended = matches!(target, ApplyTarget::Both);
            assert_eq!(bytes.windows(4).any(|w| w == b"TREE"), extended);
            assert_eq!(bytes.windows(4).any(|w| w == b"UNTR"), extended);
            let repo = Repository::discover(root)?;
            reset_hotpath_counters();
            repo.apply_patches(&patches, target, false)?;
            let work = hotpath_counters();
            eprintln!(
                "siblings={n} extended={extended} bytes={} decoded={}",
                work.index_snapshot_bytes, work.checked_index_decodes
            );
            assert_eq!(work.index_snapshot_bytes, bytes.len(), "{work:?}");
            assert_eq!(work.checked_index_decodes, 1, "{work:?}");
            let staged = repo.write_tree(false, None)?;
            std::fs::write(root.join("hot/a"), b"new\n")?;
            git(root, &["read-tree", "--empty"])?;
            git(root, &["add", "-A"])?;
            assert_eq!(
                git(root, &["write-tree"])?.stdout,
                format!("{staged}\n").as_bytes()
            );
        }
    }
    Ok(())
}
