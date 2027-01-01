//! Wave 23 Lane 3 CLI byte-for-byte parity tests against black-box C Git across
//! SHA-1 and SHA-256 covering `blame -w -C -C` (`W23-H`), `diff --dirstat=files,0`
//! (`W23-J`), and crowded 4-slot / `R050` rename tie-breaking (`W23-K`).

use std::fs;

use crate::support::{Result, fixture, git, same_subprocess};

#[test]
fn blame_w_cc_and_worktree_cli_parity_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = fixture(hash)?;
        let root = tmp.path();

        let block_a: String = (0..10)
            .map(|i| format!("    unsigned long metric_alpha_{i:02} = idx + {i} * 3;\n"))
            .collect();
        let block_b: String = (0..10)
            .map(|i| format!("    unsigned long metric_beta_{i:02} = idx + {i} * 5;\n"))
            .collect();
        fs::write(
            root.join("src_a.c"),
            format!("int head_a(void) {{ return 1; }}\n{block_a}"),
        )?;
        fs::write(
            root.join("src_b.c"),
            format!("int head_b(void) {{ return 2; }}\n{block_b}"),
        )?;
        fs::write(root.join("main.c"), "int main_start(void) { return 0; }\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "initial"])?;

        // Copy block_a with altered whitespace while modifying src_a and unrelated files.
        let ws_block_a: String = (0..10)
            .map(|i| format!("\tunsigned   long  metric_alpha_{i:02} = idx + {i} * 3;\n"))
            .collect();
        fs::write(
            root.join("main.c"),
            format!("int main_start(void) {{ return 0; }}\n{ws_block_a}"),
        )?;
        fs::write(root.join("src_a.c"), "int head_a(void) { return 99; }\n")?;
        git(root, &["commit", "-qam", "copy from src_a with ws"])?;

        // Create a brand new file copying from untouched src_b (-C -C catches creation!).
        let ws_block_b: String = (0..10)
            .map(|i| format!("  unsigned long  metric_beta_{i:02}  =  idx + {i} * 5;\n"))
            .collect();
        fs::write(
            root.join("created.c"),
            format!("int created_top(void) {{ return 0; }}\n{ws_block_b}"),
        )?;
        git(root, &["add", "created.c"])?;
        git(root, &["commit", "-qm", "create copying from src_b"])?;

        git(root, &["repack", "-adq"])?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;

        for args in [
            vec!["blame", "main.c"],
            vec!["blame", "HEAD", "--", "main.c"],
            vec!["blame", "-w", "-C", "-C", "HEAD", "--", "main.c"],
            vec!["blame", "-w", "-C", "-C", "-p", "HEAD", "--", "main.c"],
            vec![
                "blame",
                "-w",
                "-C",
                "-C",
                "--line-porcelain",
                "HEAD",
                "--",
                "created.c",
            ],
            vec!["blame", "-w", "-C", "-C", "-C", "HEAD", "--", "created.c"],
        ] {
            same_subprocess(root, &args)?;
        }
    }
    Ok(())
}

#[test]
fn diff_dirstat_files_and_variants_cli_parity_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = fixture(hash)?;
        let root = tmp.path();

        for i in 0..20 {
            let sub = root.join(format!("area_{i:02}/sub"));
            fs::create_dir_all(&sub)?;
            fs::write(
                sub.join("file.txt"),
                format!("area {i} line one\narea {i} line two\n").repeat(8),
            )?;
        }
        fs::write(
            root.join("exact_move.txt"),
            "exact move content line\n".repeat(12),
        )?;
        fs::write(
            root.join("inexact_move.txt"),
            "inexact move content line\n".repeat(12),
        )?;
        fs::write(root.join("mode_only.sh"), "#!/bin/sh\necho ok\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;

        for i in 0..20 {
            let sub = root.join(format!("area_{i:02}/sub"));
            fs::write(
                sub.join("file.txt"),
                format!("area {i} updated\narea {i} line two\n").repeat(8),
            )?;
        }
        fs::create_dir_all(root.join("moved"))?;
        fs::rename(
            root.join("exact_move.txt"),
            root.join("moved/exact_move.txt"),
        )?;
        fs::remove_file(root.join("inexact_move.txt"))?;
        fs::write(
            root.join("moved/inexact_move.txt"),
            format!(
                "{}extra changed tail\n",
                "inexact move content line\n".repeat(11)
            ),
        )?;
        git(root, &["update-index", "--chmod=+x", "mode_only.sh"])?;
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-qm", "changes"])?;

        for args in [
            vec!["diff", "--dirstat=files,0", "HEAD~1..HEAD"],
            vec!["diff", "--dirstat=files,0", "--no-renames", "HEAD~1..HEAD"],
            vec!["diff", "--dirstat=files,cumulative,0", "HEAD~1..HEAD"],
            vec!["diff", "--dirstat=changes,0", "HEAD~1..HEAD"],
            vec!["diff", "--dirstat=lines,0", "HEAD~1..HEAD"],
            vec!["diff", "--dirstat=files,0", "--summary", "HEAD~1..HEAD"],
            vec!["diff", "--shortstat", "HEAD~1..HEAD"],
        ] {
            same_subprocess(root, &args)?;
        }
    }
    Ok(())
}

#[test]
fn diff_rename_slot_ties_and_r050_cli_parity_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = fixture(hash)?;
        let root = tmp.path();

        let shared: String = (0..30)
            .map(|i| format!("shared_block_line_{i:02} = compute(arg_{i:02});\n"))
            .collect();
        // Create 12 deleted sources with exact-tie pairs and R050 boundary cases.
        for i in 0..12 {
            let unique: String = (0..10)
                .map(|j| format!("unique_src_{i:02}_{j:02}();\n"))
                .collect();
            fs::write(
                root.join(format!("old/f_{i:02}.c")),
                format!("{shared}{unique}"),
            )
            .or_else(|_| {
                fs::create_dir_all(root.join("old"))?;
                fs::write(
                    root.join(format!("old/f_{i:02}.c")),
                    format!("{shared}{unique}"),
                )
            })?;
        }
        // Create two sources with identical similarity scores to test slot ordering.
        for (idx, pct) in [10usize, 20, 85, 30, 85].iter().enumerate() {
            let body: String = (0..100)
                .map(|line| {
                    if line < *pct {
                        format!("tie_shared_line_{line:03}\n")
                    } else {
                        format!("tie_only_{idx}_{line:03}\n")
                    }
                })
                .collect();
            fs::create_dir_all(root.join(format!("t/p{idx:02}")))?;
            fs::write(root.join(format!("t/p{idx:02}/x.c")), body)?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;

        fs::remove_dir_all(root.join("old"))?;
        fs::remove_dir_all(root.join("t"))?;
        fs::create_dir_all(root.join("new"))?;
        for k in 0..8 {
            let unique: String = (0..10)
                .map(|j| format!("unique_dst_{k:02}_{j:02}();\n"))
                .collect();
            fs::write(
                root.join(format!("new/g_{k:02}.c")),
                format!("{shared}{unique}"),
            )?;
        }
        let tie_dest: String = (0..100)
            .map(|line| format!("tie_shared_line_{line:03}\n"))
            .collect();
        fs::write(root.join("new/tie_dest.c"), tie_dest)?;
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-qm", "rename matrix"])?;

        for args in [
            vec!["diff", "--raw", "-l0", "HEAD~1", "HEAD"],
            vec!["diff", "--raw", "-l2000", "HEAD~1", "HEAD"],
            vec!["diff", "--shortstat", "-l0", "HEAD~1", "HEAD"],
            vec!["diff", "--stat", "-l0", "HEAD~1", "HEAD"],
            vec!["diff", "--dirstat=files,0", "-l0", "HEAD~1", "HEAD"],
        ] {
            same_subprocess(root, &args)?;
        }
    }
    Ok(())
}
