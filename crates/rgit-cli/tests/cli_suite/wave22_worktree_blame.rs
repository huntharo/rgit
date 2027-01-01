//! Wave 22 Lane 2 CLI byte-for-byte parity tests against C Git across SHA-1
//! and SHA-256 for `status -uno`, `diff --cached --stat`, cold `write-tree`,
//! `sparse-checkout`, sparse-index `diff`, and `blame`.

use std::{
    fs,
    time::{Duration, SystemTime},
};

use crate::support::{Result, fixture, git, rgit_subprocess, same_subprocess};

fn age_index(root: &std::path::Path) -> Result {
    fs::File::options()
        .write(true)
        .open(root.join(".git/index"))?
        .set_modified(SystemTime::now() + Duration::from_secs(5))?;
    Ok(())
}

#[test]
fn status_uno_and_no_ahead_behind_cli_parity_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = fixture(hash)?;
        let root = tmp.path();
        fs::write(root.join(".gitattributes"), "*.txt text\n")?;
        for i in 0..8 {
            let d = root.join(format!("dir{i}"));
            fs::create_dir(&d)?;
            fs::write(d.join("a.txt"), format!("line {i}\n"))?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;
        git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
        git(
            root,
            &[
                "config",
                "remote.origin.fetch",
                "+refs/heads/*:refs/remotes/origin/*",
            ],
        )?;
        git(root, &["config", "branch.main.remote", "origin"])?;
        git(root, &["config", "branch.main.merge", "refs/heads/main"])?;
        fs::write(root.join("dir0/a.txt"), "ahead 1\n")?;
        git(root, &["commit", "-qam", "ahead 1"])?;
        fs::write(root.join("untracked-root.txt"), "hidden\n")?;
        fs::write(root.join("dir1/untracked.txt"), "hidden\n")?;
        age_index(root)?;

        for args in [
            vec!["status", "-uno"],
            vec!["status", "-uno", "--no-ahead-behind"],
            vec!["status", "-uno", "--porcelain=v1"],
            vec!["status", "-uno", "--porcelain=v1", "-b"],
            vec!["status", "-uno", "--porcelain=v2", "-b"],
            vec![
                "status",
                "-uno",
                "--porcelain=v2",
                "-b",
                "--no-ahead-behind",
            ],
        ] {
            same_subprocess(root, &args)?;
        }

        // Dirty tracked file under -uno must still be reported identically.
        fs::write(root.join("dir2/a.txt"), "dirty\n")?;
        for args in [
            vec!["status", "-uno"],
            vec!["status", "-uno", "--no-ahead-behind"],
            vec!["status", "-uno", "--porcelain=v1"],
        ] {
            same_subprocess(root, &args)?;
        }
    }
    Ok(())
}

#[test]
fn diff_cached_stat_and_write_tree_cold_cli_parity_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = fixture(hash)?;
        let root = tmp.path();
        fs::write(root.join(".gitattributes"), "*.bin binary\n")?;
        for d in 0..16 {
            let sub = root.join(format!("pkg{d:02}/src"));
            fs::create_dir_all(&sub)?;
            fs::write(sub.join("lib.rs"), format!("pub fn f{d}() {{}}\n"))?;
            fs::write(sub.join("data.bin"), format!("bin{d}"))?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "init"])?;
        git(root, &["repack", "-adq"])?;

        // Modify files in two directories and stage them -> partial TREE extension.
        fs::write(
            root.join("pkg00/src/lib.rs"),
            "pub fn f0() {\n    let x = 1;\n}\n",
        )?;
        fs::write(root.join("pkg07/src/data.bin"), "bin7-updated")?;
        fs::write(root.join("added.txt"), "new staged file\n")?;
        git(root, &["add", "-A"])?;

        same_subprocess(root, &["diff", "--cached", "--stat"])?;
        same_subprocess(root, &["diff", "--cached", "--name-status"])?;

        // Cold write-tree parity after stripping TREE extension.
        let rows = git(root, &["ls-files", "--stage", "-z"])?;
        fs::remove_file(root.join(".git/index"))?;
        let mut child = std::process::Command::new("git")
            .current_dir(root)
            .args(["update-index", "-z", "--index-info"])
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            std::io::Write::write_all(&mut stdin, &rows.stdout)?;
        }
        assert!(child.wait()?.success());

        same_subprocess(root, &["write-tree"])?;
    }
    Ok(())
}

#[test]
fn sparse_checkout_set_and_sparse_diff_cli_parity_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = fixture(hash)?;
        let root = tmp.path();
        fs::write(root.join("root.txt"), "root\n")?;
        for d in 0..10 {
            let sub = root.join(format!("mod{d:02}"));
            fs::create_dir(&sub)?;
            for f in 0..4 {
                fs::write(sub.join(format!("f{f}.rs")), format!("// {d}-{f}\n"))?;
            }
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;
        git(root, &["repack", "-adq"])?;
        age_index(root)?;

        // Cone + sparse-index set via rgit CLI, then verify parity with git diff & status.
        let out = rgit_subprocess(
            root,
            &[
                "sparse-checkout",
                "set",
                "--cone",
                "--sparse-index",
                "mod00",
                "mod03",
            ],
        )?;
        assert!(
            out.status.success(),
            "{hash}: sparse-checkout set failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(root.join("mod00/f0.rs").exists());
        assert!(root.join("mod03/f3.rs").exists());
        assert!(!root.join("mod01").exists());
        same_subprocess(root, &["diff"])?;
        same_subprocess(root, &["diff", "--stat"])?;
        same_subprocess(root, &["status", "--porcelain=v1"])?;

        // Modify an in-cone file and check sparse diff parity.
        fs::write(root.join("mod00/f0.rs"), "// modified\n")?;
        same_subprocess(root, &["diff", "--stat"])?;
        fs::write(root.join("mod00/f0.rs"), "// 0-0\n")?;
        age_index(root)?;

        // Non-cone set via rgit CLI and verify parity with git status & diff.
        let out = rgit_subprocess(
            root,
            &[
                "sparse-checkout",
                "set",
                "--no-cone",
                "/root.txt",
                "/mod02/*",
            ],
        )?;
        assert!(
            out.status.success(),
            "{hash}: sparse-checkout set --no-cone failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(root.join("root.txt").exists());
        assert!(root.join("mod02/f0.rs").exists());
        assert!(!root.join("mod03").exists());
        same_subprocess(root, &["status", "--porcelain=v1"])?;
        same_subprocess(root, &["diff"])?;
    }
    Ok(())
}

#[test]
fn blame_human_and_porcelain_cli_parity_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = fixture(hash)?;
        let root = tmp.path();
        let mut lines: Vec<String> = (0..60).map(|i| format!("initial line {i:03}\n")).collect();
        fs::write(root.join("src.txt"), lines.concat())?;
        git(root, &["add", "src.txt"])?;
        git(root, &["commit", "-qm", "init"])?;

        for step in 1..=80usize {
            let idx = (step * 7) % lines.len();
            lines[idx] = format!("commit {step:03} touched line {idx:03}\n");
            fs::write(root.join("src.txt"), lines.concat())?;
            git(root, &["commit", "-qam", &format!("c{step:03}")])?;
        }
        git(root, &["repack", "-adq"])?;
        git(
            root,
            &["commit-graph", "write", "--reachable", "--changed-paths"],
        )?;

        for args in [
            vec!["blame", "src.txt"],
            vec!["blame", "-L", "1,15", "src.txt"],
            vec!["blame", "-L", "45,60", "src.txt"],
            vec!["blame", "-s", "src.txt"],
            vec!["blame", "-n", "src.txt"],
            vec!["blame", "-c", "src.txt"],
            vec!["blame", "--minimal", "src.txt"],
            vec!["blame", "--porcelain", "src.txt"],
        ] {
            same_subprocess(root, &args)?;
        }
    }
    Ok(())
}
