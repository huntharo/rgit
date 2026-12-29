//! W11-P4. Grow the number of untouched paths independently of the number
//! of distinct tree objects. A packed ID needs just one existence check.
use crate::common::{Result, git, git_command};
use rgit_core::{
    Repository,
    patch_exchange::parse,
    store::{
        hotpath_counters,
        odb::{odb_perf_counters, reset_odb_perf_counters},
        reset_hotpath_counters,
    },
    write::ApplyTarget,
};
use std::{fs, io::Write, process::Stdio};

fn edit(path: &str) -> Result<Vec<rgit_core::patch_exchange::FilePatch>> {
    Ok(parse(
        format!(
            "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-old\n+new\n"
        )
        .as_bytes(),
        1,
        false,
    )?)
}

#[test]
fn repeated_packed_subtrees_share_one_probe_per_distinct_tree() -> Result {
    for n in [16, 32, 64] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-qb", "main"])?;
        fs::create_dir_all(root.join("hot/sub"))?;
        fs::write(root.join("hot/sub/f"), b"old\n")?;
        for i in 0..n {
            let dir = root.join(format!("d{i}/sub"));
            fs::create_dir_all(&dir)?;
            fs::write(dir.join("f"), b"cold\n")?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;
        git(root, &["repack", "-adq"])?;
        let repo = Repository::discover(root)?;
        repo.apply_patches(&edit("hot/sub/f")?, ApplyTarget::Both, false)?;
        reset_hotpath_counters();
        reset_odb_perf_counters();
        let actual = repo.write_tree(false, None)?;
        let work = hotpath_counters();
        let odb = odb_perf_counters();
        assert_eq!((work.tree_hashes, work.tree_writes), (3, 3), "{work:?}");
        assert_eq!(work.commit_blob_candidates, 1);
        assert!(
            work.header_lookups <= 1 && work.odb_tree_reads <= 3,
            "{work:?}"
        );
        // The first write also checks each new tree for preexisting
        // storage. A warm pass only needs the two distinct packed IDs.
        reset_hotpath_counters();
        reset_odb_perf_counters();
        assert_eq!(repo.write_tree(false, None)?, actual);
        assert_eq!(hotpath_counters().tree_writes, 0);
        assert_eq!(hotpath_counters().header_lookups, 0);
        assert_eq!(odb_perf_counters().pack_idx_searches, 2, "n={n}");
        assert!(odb.pack_idx_searches <= 12, "n={n}: {odb:?}");
        eprintln!(
            "n={n} tree writes={} packed probes={}",
            work.tree_writes, odb.pack_idx_searches
        );
        // Discard TREE and reconstruct from scratch using the worktree.
        git(root, &["read-tree", "--empty"])?;
        git(root, &["add", "-A"])?;
        assert_eq!(
            git(root, &["write-tree"])?.stdout,
            format!("{actual}\n").as_bytes()
        );
    }
    Ok(())
}

#[test]
fn large_writer_checksums_cover_early_and_late_edits_and_refuse_corruption() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        git(root, &["config", "core.ignorecase", "false"])?;
        for path in ["a", "z"] {
            fs::write(root.join(path), b"old\n")?;
        }
        git(root, &["add", "a", "z"])?;
        let oid = String::from_utf8(git(root, &["rev-parse", ":a"])?.stdout)?;
        // Long, sorted, index-only names cross the parallel checksum
        // threshold without creating thousands of files in the test tree.
        let mut child = git_command(root)
            .args(["update-index", "--index-info"])
            .stdin(Stdio::piped())
            .spawn()?;
        let mut input = std::io::BufWriter::new(child.stdin.take().ok_or("stdin")?);
        let padding = "p".repeat(200);
        for i in 0..16_384 {
            writeln!(input, "100644 {}\tcold/{i:05}{padding}", oid.trim())?;
        }
        input.flush()?;
        drop(input);
        assert!(child.wait()?.success());
        git(root, &["write-tree"])?;
        let path = root.join(".git/index");
        let initial = fs::read(&path)?;
        assert!(initial.len() > 4 * 1024 * 1024);
        let repo = Repository::discover(root)?;
        for name in ["a", "z"] {
            fs::write(&path, &initial)?;
            repo.apply_patches(&edit(name)?, ApplyTarget::Index, false)?;
            let tree = repo.write_tree(false, None)?;
            let refreshed = fs::read(&path)?;
            assert_eq!(
                git(root, &["write-tree"])?.stdout,
                format!("{tree}\n").as_bytes()
            );
            assert_eq!(fs::read(&path)?, refreshed);
            // Build the independent tree from the original rows and edit.
            fs::write(&path, &initial)?;
            fs::write(root.join(name), b"new\n")?;
            git(root, &["add", name])?;
            assert_eq!(
                git(root, &["write-tree"])?.stdout,
                format!("{tree}\n").as_bytes()
            );
            fs::write(root.join(name), b"old\n")?;
        }
        let mut bad = initial;
        bad[16] ^= 1;
        fs::write(&path, &bad)?;
        assert!(
            repo.apply_patches(&edit("z")?, ApplyTarget::Index, false)
                .is_err()
        );
        assert!(repo.write_tree(false, None).is_err());
        assert_eq!(fs::read(&path)?, bad);
        assert!(!root.join(".git/index.lock").exists());
    }
    Ok(())
}
