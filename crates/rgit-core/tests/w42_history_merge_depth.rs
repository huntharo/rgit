//! Wave 42-4 (PWR-779): Core tests for octopus `--remerge-diff` (`REQ-MERGE-821`)
//! and combined merge patch IDs (`REQ-MERGE-827`).

use std::fs;
use std::path::Path;

use crate::common::{Result, fsck, git};
use rgit_core::{
    ObjectId, Repository,
    patch_id::{self, Mode},
    store::HashKind,
};

const FORMATS: [&str; 2] = ["sha1", "sha256"];

fn init(dir: &Path, format: &str) -> Result {
    git(
        dir,
        &[
            "init",
            "-q",
            "-b",
            "main",
            &format!("--object-format={format}"),
        ],
    )?;
    Ok(())
}

fn rev(dir: &Path, spec: &str) -> Result<ObjectId> {
    let out = git(dir, &["rev-parse", "--verify", "-q", spec])?;
    let hex = String::from_utf8_lossy(&out.stdout);
    Ok(ObjectId::from_hex(hex.trim().as_bytes())?)
}

fn count_loose_objects(dir: &Path) -> Result<usize> {
    let mut count = 0usize;
    let objects_dir = dir.join(".git/objects");
    for entry in fs::read_dir(&objects_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.len() == 2 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
            count += fs::read_dir(entry.path())?.count();
        }
    }
    Ok(count)
}

#[test]
fn remerge_diff_supports_octopus_merges_in_memory() -> Result {
    for format in FORMATS {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        init(root, format)?;

        fs::write(root.join("base.txt"), "line1\nline2\nline3\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;

        for (branch, file, content) in [
            ("b1", "f1.txt", "branch 1\n"),
            ("b2", "f2.txt", "branch 2\n"),
            ("b3", "f3.txt", "branch 3\n"),
        ] {
            git(root, &["checkout", "-qb", branch, "main"])?;
            fs::write(root.join(file), content)?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", branch])?;
        }

        git(root, &["checkout", "-q", "main"])?;
        fs::write(root.join("main.txt"), "main\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "main advance"])?;

        // Clean 4-parent octopus merge (main + b1 + b2 + b3).
        git(
            root,
            &["merge", "--no-ff", "-m", "clean octopus", "b1", "b2", "b3"],
        )?;
        let clean_octo = rev(root, "HEAD")?;
        let objects_before = count_loose_objects(root)?;

        let repo = Repository::discover_history(root)?;
        let clean_patch = repo
            .remerge_patch(clean_octo, &[])?
            .ok_or("expected Some patch for octopus merge")?;
        assert!(
            clean_patch.is_empty(),
            "clean octopus merge should have empty remerge-diff, got: {}",
            String::from_utf8_lossy(&clean_patch)
        );
        // Must remain strictly in-memory: zero loose objects written.
        assert_eq!(count_loose_objects(root)?, objects_before);

        // Amend the octopus merge with manual edits ("evil octopus merge"):
        // modify f1.txt, add extra.txt, delete f3.txt.
        fs::write(root.join("f1.txt"), "branch 1 edited in merge\n")?;
        fs::write(root.join("extra.txt"), "extra manual file\n")?;
        git(root, &["rm", "-q", "f3.txt"])?;
        git(root, &["add", "f1.txt", "extra.txt"])?;
        git(root, &["commit", "-q", "--amend", "--no-edit"])?;
        let evil_octo = rev(root, "HEAD")?;
        let objects_before_evil = count_loose_objects(root)?;

        let repo = Repository::discover_history(root)?;
        let evil_patch = repo
            .remerge_patch(evil_octo, &[])?
            .ok_or("expected Some patch for edited octopus merge")?;
        let text = String::from_utf8_lossy(&evil_patch);
        assert!(text.contains("diff --git a/f1.txt b/f1.txt"), "{text}");
        assert!(
            text.contains("-branch 1\n+branch 1 edited in merge\n"),
            "{text}"
        );
        assert!(
            text.contains("diff --git a/extra.txt b/extra.txt"),
            "{text}"
        );
        assert!(text.contains("+extra manual file\n"), "{text}");
        assert!(text.contains("diff --git a/f3.txt b/f3.txt"), "{text}");
        assert!(text.contains("-branch 3\n"), "{text}");
        assert!(
            !text.contains("f2.txt"),
            "untouched f2.txt should not appear: {text}"
        );
        assert!(
            !text.contains("main.txt"),
            "untouched main.txt should not appear: {text}"
        );
        assert_eq!(count_loose_objects(root)?, objects_before_evil);

        // Pathspec filtering on octopus remerge-diff.
        let filtered = repo
            .remerge_patch(evil_octo, &[b"extra.txt".to_vec()])?
            .ok_or("expected Some filtered patch")?;
        let filtered_text = String::from_utf8_lossy(&filtered);
        assert!(filtered_text.contains("extra.txt"), "{filtered_text}");
        assert!(!filtered_text.contains("f1.txt"), "{filtered_text}");
        assert!(!filtered_text.contains("f3.txt"), "{filtered_text}");

        fsck(root)?;
    }
    Ok(())
}

fn collect_patch_ids(
    input: &[u8],
    hash: HashKind,
    mode: Mode,
) -> Result<Vec<(ObjectId, ObjectId)>> {
    let mut rows = Vec::new();
    patch_id::read(input, hash, mode, |entry| {
        rows.push((entry.patch, entry.commit));
        Ok(())
    })?;
    Ok(rows)
}

#[test]
fn patch_id_handles_combined_merge_patches_without_prefix_collisions() -> Result {
    for (format, hash) in [("sha1", HashKind::Sha1), ("sha256", HashKind::Sha256)] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        init(root, format)?;

        fs::write(root.join("a.txt"), "1\n2\n3\n4\n5\n")?;
        fs::write(root.join("b.txt"), "x\ny\nz\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;

        git(root, &["checkout", "-qb", "side"])?;
        fs::write(root.join("a.txt"), "1-side\n2\n3\n4\n5\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "side"])?;

        git(root, &["checkout", "-q", "main"])?;
        fs::write(root.join("a.txt"), "1-main\n2\n3\n4\n5\n")?;
        fs::write(root.join("b.txt"), "x-main\ny\nz\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "main1"])?;

        // 2-parent conflicting merge resolved manually + evil edit to b.txt.
        let _ = crate::common::git_command(root)
            .args(["merge", "side"])
            .output()?;
        fs::write(root.join("a.txt"), "1-resolved\n2\n3\n4\n5\n")?;
        fs::write(root.join("b.txt"), "x-evil\ny\nz\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "merge side"])?;
        let merge2_id = rev(root, "HEAD")?;

        // 3-parent octopus merge with an evil edit so `show --cc` / `-c` emits @@@@ hunks.
        for (br, f) in [("p2", "c.txt"), ("p3", "d.txt")] {
            git(root, &["checkout", "-qb", br, "main"])?;
            fs::write(root.join(f), format!("{br}\n"))?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", br])?;
        }
        git(root, &["checkout", "-q", "main"])?;
        git(root, &["merge", "--no-ff", "-m", "octo", "p2", "p3"])?;
        fs::write(root.join("a.txt"), "1-octo\n2\n3\n4\n5\n")?;
        git(root, &["add", "a.txt"])?;
        git(root, &["commit", "-q", "--amend", "--no-edit"])?;
        let merge3_id = rev(root, "HEAD")?;

        let m2_hex = merge2_id.to_hex().to_string();
        let m3_hex = merge3_id.to_hex().to_string();
        for flag in ["--cc", "-c"] {
            let patch2 = git(root, &["show", flag, &m2_hex])?.stdout;
            let patch3 = git(root, &["show", flag, &m3_hex])?.stdout;
            let combined_stream = [patch2.as_slice(), patch3.as_slice()].concat();

            for mode in [Mode::Stable, Mode::Unstable, Mode::Verbatim] {
                let ids2 = collect_patch_ids(&patch2, hash, mode)?;
                assert_eq!(ids2.len(), 1, "expected 1 patch ID for 2-parent {flag}");
                assert_eq!(ids2[0].1, merge2_id);

                let ids3 = collect_patch_ids(&patch3, hash, mode)?;
                assert_eq!(ids3.len(), 1, "expected 1 patch ID for 3-parent {flag}");
                assert_eq!(ids3[0].1, merge3_id);
                assert_ne!(
                    ids2[0].0, ids3[0].0,
                    "distinct combined patches must not hash identically"
                );

                // Multi-commit stream emits both commits cleanly without splitting files.
                let stream_ids = collect_patch_ids(&combined_stream, hash, mode)?;
                assert_eq!(stream_ids, vec![ids2[0], ids3[0]]);
            }
        }

        // Multi-column prefix sensitivity:
        // "- line" (removed from parent 1) vs " -line" (removed from parent 2)
        // and "+ line" (added vs parent 1) vs " +line" (added vs parent 2)
        // MUST NOT collide in Stable, Unstable, or Verbatim modes!
        let p_minus_col0 = concat!(
            "diff --cc f.txt\n",
            "index 1111111,2222222..3333333\n",
            "--- a/f.txt\n",
            "+++ b/f.txt\n",
            "@@@ -1,2 -1,1 +1,1 @@@\n",
            "- alpha\n",
            "  keep\n",
        );
        let p_minus_col1 = concat!(
            "diff --cc f.txt\n",
            "index 1111111,2222222..3333333\n",
            "--- a/f.txt\n",
            "+++ b/f.txt\n",
            "@@@ -1,1 -1,2 +1,1 @@@\n",
            " -alpha\n",
            "  keep\n",
        );
        let p_plus_col0 = concat!(
            "diff --cc f.txt\n",
            "index 1111111,2222222..3333333\n",
            "--- a/f.txt\n",
            "+++ b/f.txt\n",
            "@@@ -1,1 -1,2 +1,2 @@@\n",
            "+ beta\n",
            "  keep\n",
        );
        let p_plus_col1 = concat!(
            "diff --cc f.txt\n",
            "index 1111111,2222222..3333333\n",
            "--- a/f.txt\n",
            "+++ b/f.txt\n",
            "@@@ -1,2 -1,1 +1,2 @@@\n",
            " +beta\n",
            "  keep\n",
        );
        for mode in [Mode::Stable, Mode::Unstable, Mode::Verbatim] {
            let m0 = collect_patch_ids(p_minus_col0.as_bytes(), hash, mode)?[0].0;
            let m1 = collect_patch_ids(p_minus_col1.as_bytes(), hash, mode)?[0].0;
            assert_ne!(m0, m1, "'- ' and ' -' combined prefixes must not collide");

            let pl0 = collect_patch_ids(p_plus_col0.as_bytes(), hash, mode)?[0].0;
            let pl1 = collect_patch_ids(p_plus_col1.as_bytes(), hash, mode)?[0].0;
            assert_ne!(pl0, pl1, "'+ ' and ' +' combined prefixes must not collide");
        }

        // Body whitespace normalization vs verbatim:
        let p_body_ws = concat!(
            "diff --cc f.txt\n",
            "index 1111111,2222222..3333333\n",
            "--- a/f.txt\n",
            "+++ b/f.txt\n",
            "@@@ -1,2 -1,1 +1,1 @@@\n",
            "- a l p h a  \n",
            "  keep\n",
        );
        assert_eq!(
            collect_patch_ids(p_minus_col0.as_bytes(), hash, Mode::Stable)?[0].0,
            collect_patch_ids(p_body_ws.as_bytes(), hash, Mode::Stable)?[0].0,
            "stable mode normalizes body whitespace while keeping prefix columns"
        );
        assert_ne!(
            collect_patch_ids(p_minus_col0.as_bytes(), hash, Mode::Verbatim)?[0].0,
            collect_patch_ids(p_body_ws.as_bytes(), hash, Mode::Verbatim)?[0].0,
            "verbatim mode preserves body whitespace"
        );

        // Stable mode is file-order independent across multi-file combined diffs,
        // while unstable mode depends on file order.
        let file_a = concat!(
            "diff --cc a.txt\n",
            "index 1111111,2222222..3333333\n",
            "--- a/a.txt\n",
            "+++ b/a.txt\n",
            "@@@ -1,2 -1,1 +1,1 @@@\n",
            "- one\n",
            "  keep\n",
        );
        let file_b = concat!(
            "diff --cc b.txt\n",
            "index 4444444,5555555..6666666\n",
            "--- a/b.txt\n",
            "+++ b/b.txt\n",
            "@@@ -1,2 -1,1 +1,2 @@@\n",
            " +two\n",
            "  same\n",
        );
        let ab = format!("{file_a}{file_b}");
        let ba = format!("{file_b}{file_a}");
        assert_eq!(
            collect_patch_ids(ab.as_bytes(), hash, Mode::Stable)?[0].0,
            collect_patch_ids(ba.as_bytes(), hash, Mode::Stable)?[0].0,
        );
        assert_ne!(
            collect_patch_ids(ab.as_bytes(), hash, Mode::Unstable)?[0].0,
            collect_patch_ids(ba.as_bytes(), hash, Mode::Unstable)?[0].0,
        );

        // Malformed combined hunks are refused explicitly.
        let bad_mixed = concat!(
            "diff --cc f.txt\n",
            "index 1111111,2222222..3333333\n",
            "--- a/f.txt\n",
            "+++ b/f.txt\n",
            "@@@ -1,1 -1,1 +1,1 @@@\n",
            "-+invalid\n",
        );
        assert!(collect_patch_ids(bad_mixed.as_bytes(), hash, Mode::Stable).is_err());

        fsck(root)?;
    }
    Ok(())
}
