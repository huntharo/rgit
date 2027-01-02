//! Wave 25 Lane 3 (`PWR-1361`) black-box C Git differential parity (SHA-1 &
//! SHA-256), corrupt-index checksum precedence, and `--features failpoints`
//! crash-recovery coverage (including compact v4 delta checkout journal and
//! `add -A` atomicity).

use crate::support::{Result, fixture, git, rgit, same_subprocess};
use std::fs;
use std::path::Path;
use std::process::Output;
use std::time::{Duration, SystemTime};

fn rgit_ok(root: &Path, args: &[&str]) -> Result<Output> {
    let out = rgit(root, args)?;
    assert!(
        out.status.success(),
        "rgit {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out)
}

fn settle_index_future(root: &Path) -> Result {
    fs::File::options()
        .write(true)
        .open(root.join(".git/index"))?
        .set_modified(SystemTime::now() + Duration::from_secs(5))?;
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
fn rgit_subprocess_env(root: &Path, args: &[&str], failpoint: Option<&str>) -> Result<Output> {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C");
    if let Some(fp) = failpoint {
        cmd.env("RGIT_FAILPOINT", fp);
    }
    Ok(cmd.output()?)
}

/// Build a >700-file skewed repository (>64 KiB index) with regular files,
/// executables, symlinks (Unix), `.gitignore`, `.gitattributes`, empty files,
/// and multiple commits so every Wave 25 Lane 3 fast path activates.
fn populate_daily_matrix(root: &Path) -> Result {
    fs::write(root.join(".gitignore"), "*.ign\nignored_dir/\n")?;
    fs::write(root.join(".gitattributes"), "*.crlf text eol=crlf\n")?;
    fs::write(root.join("doc.crlf"), b"alpha\r\nbeta\r\n")?;
    fs::write(root.join("empty.txt"), b"")?;
    fs::write(root.join("no_nl.txt"), b"line1\nline2")?;
    for i in 0..640 {
        let bucket = i % 8;
        let sub = (i / 8) % 4;
        let d = root.join(format!("src/vs/pkg{bucket:02}/sub{sub:02}"));
        fs::create_dir_all(&d)?;
        fs::write(
            d.join(format!("file_{i:04}.ts")),
            format!("export const x{i} = {i};\n"),
        )?;
    }
    for i in 0..160 {
        let d = root.join(format!("docs/g{:02}", i % 4));
        fs::create_dir_all(&d)?;
        fs::write(d.join(format!("doc_{i:04}.md")), format!("# Doc {i}\n"))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        fs::write(root.join("run.sh"), "#!/bin/sh\necho ok\n")?;
        fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o755))?;
        symlink("doc.crlf", root.join("link_doc"))?;
    }
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", "base"])?;

    // Add 10 commits so both HEAD~1 and distant HEAD~10 checkouts exercise
    // additions, deletions, and modifications across the index.
    for step in 1..=10 {
        fs::write(
            root.join(format!(
                "src/vs/pkg{:02}/sub00/file_{:04}.ts",
                step % 8,
                step
            )),
            format!("export const step = {step};\n"),
        )?;
        fs::write(
            root.join(format!("docs/g00/step_{step:02}.md")),
            format!("step {step}\n"),
        )?;
        if step > 1 {
            let prev = root.join(format!("docs/g00/step_{:02}.md", step - 1));
            if prev.exists() {
                fs::remove_file(prev)?;
            }
        }
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-qm", &format!("step {step}")])?;
    }
    settle_index_future(root)?;
    assert!(
        fs::metadata(root.join(".git/index"))?.len() >= 64 * 1024,
        "index must exceed 64 KiB overlap threshold"
    );
    Ok(())
}

#[test]
fn dual_hash_five_daily_commands_parity_matrix() -> Result {
    for hash in ["sha1", "sha256"] {
        let origin = fixture(hash)?;
        populate_daily_matrix(origin.path())?;

        // 1. Clean read-only parity: status -uno, diff --stat, diff-files --raw, diff --cached --stat
        for args in [
            vec!["status", "-uno"],
            vec!["status", "--porcelain=v1", "-uno"],
            vec!["diff", "--stat"],
            vec!["diff-files", "--raw"],
            vec!["diff", "--cached", "--stat"],
            vec!["diff-index", "--cached", "HEAD"],
        ] {
            same_subprocess(origin.path(), &args)?;
        }

        // 2. Dirty + untracked + ignored + symlink + mode flip parity on two identical clones.
        let c_git = tempfile::tempdir()?;
        let c_rgit = tempfile::tempdir()?;
        let p_git = c_git.path().join("repo");
        let p_rgit = c_rgit.path().join("repo");
        for dst in [&p_git, &p_rgit] {
            git(
                origin.path(),
                &[
                    "clone",
                    "-q",
                    origin.path().to_str().ok_or("origin path")?,
                    dst.to_str().ok_or("dst path")?,
                ],
            )?;
            settle_index_future(dst)?;
            fs::write(dst.join("doc.crlf"), b"alpha\r\nbeta\r\ngamma\r\n")?;
            fs::write(dst.join("no_nl.txt"), b"line1\nline2\nline3")?;
            fs::write(dst.join("empty.txt"), b"filled\n")?;
            fs::write(
                dst.join("src/vs/pkg02/sub01/new_untracked.ts"),
                "export const u = 1;\n",
            )?;
            fs::write(dst.join("ignored.ign"), "skip\n")?;
            fs::create_dir_all(dst.join("ignored_dir"))?;
            fs::write(dst.join("ignored_dir/x.txt"), "skip\n")?;
            fs::remove_file(dst.join("docs/g01/doc_0001.md"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::{PermissionsExt, symlink};
                fs::set_permissions(dst.join("run.sh"), fs::Permissions::from_mode(0o644))?;
                fs::remove_file(dst.join("link_doc"))?;
                symlink("empty.txt", dst.join("link_doc"))?;
            }
        }

        // Verify `diff --stat`, `diff-files --raw`, and `status -uno` on dirty tree.
        for args in [
            vec!["diff", "--stat"],
            vec!["diff-files", "--raw"],
            vec!["status", "-uno"],
            vec!["status", "--porcelain=v1", "-uno"],
        ] {
            same_subprocess(&p_git, &args)?;
        }

        // Verify `add -A` parity between C Git and rgit.
        git(&p_git, &["add", "-A"])?;
        rgit_ok(&p_rgit, &["add", "-A"])?;
        for check in [
            vec!["status", "--porcelain=v1"],
            vec!["diff", "--cached", "--raw"],
            vec!["diff", "--cached", "--stat"],
            vec!["diff-index", "--cached", "HEAD"],
        ] {
            assert_eq!(
                git(&p_rgit, &check)?.stdout,
                git(&p_git, &check)?.stdout,
                "hash={hash}: post add -A mismatch for {check:?}"
            );
        }
        // Verify `diff --cached --stat` and `diff-index --cached HEAD` directly on staged repo.
        same_subprocess(&p_rgit, &["diff", "--cached", "--stat"])?;
        same_subprocess(&p_rgit, &["diff-index", "--cached", "HEAD"])?;
        git(&p_rgit, &["fsck", "--strict", "--no-dangling"])?;

        // 3. Verify `checkout -q --detach HEAD~1` and distant `HEAD~10` parity.
        for target in ["HEAD~1", "HEAD~9"] {
            let co_git = tempfile::tempdir()?;
            let co_rgit = tempfile::tempdir()?;
            let cg = co_git.path().join("repo");
            let cr = co_rgit.path().join("repo");
            for dst in [&cg, &cr] {
                git(
                    origin.path(),
                    &[
                        "clone",
                        "-q",
                        origin.path().to_str().ok_or("origin path")?,
                        dst.to_str().ok_or("dst path")?,
                    ],
                )?;
                settle_index_future(dst)?;
            }
            git(&cg, &["checkout", "-q", "--detach", target])?;
            rgit_ok(&cr, &["checkout", "-q", "--detach", target])?;
            assert_eq!(
                git(&cr, &["rev-parse", "HEAD"])?.stdout,
                git(&cg, &["rev-parse", "HEAD"])?.stdout,
                "hash={hash} target={target}: HEAD mismatch"
            );
            assert_eq!(
                git(&cr, &["status", "--porcelain=v1"])?.stdout,
                git(&cg, &["status", "--porcelain=v1"])?.stdout,
                "hash={hash} target={target}: status mismatch"
            );
            assert_eq!(
                git(&cr, &["diff-files", "--name-status"])?.stdout,
                git(&cg, &["diff-files", "--name-status"])?.stdout,
                "hash={hash} target={target}: diff-files mismatch"
            );
            git(&cr, &["fsck", "--strict", "--no-dangling"])?;
        }
    }

    // 4. Sparse-checkout cone mode parity across all 5 commands.
    let sparse = fixture("sha1")?;
    populate_daily_matrix(sparse.path())?;
    git(sparse.path(), &["sparse-checkout", "init", "--cone"])?;
    git(sparse.path(), &["sparse-checkout", "set", "docs"])?;
    settle_index_future(sparse.path())?;
    for args in [
        vec!["status", "--porcelain=v1", "-uno"],
        vec!["status", "--porcelain=v2", "-uno"],
        vec!["diff", "--stat"],
        vec!["diff", "--cached", "--stat"],
        vec!["diff-files", "--raw"],
    ] {
        same_subprocess(sparse.path(), &args)?;
    }
    fs::write(
        sparse.path().join("docs/g00/doc_0000.md"),
        "# Edited sparse\n",
    )?;
    same_subprocess(sparse.path(), &["diff", "--stat"])?;
    rgit_ok(sparse.path(), &["add", "-A"])?;
    same_subprocess(sparse.path(), &["diff", "--cached", "--stat"])?;
    git(sparse.path(), &["fsck", "--strict", "--no-dangling"])?;
    Ok(())
}

#[test]
fn corrupt_index_checksum_rejected_across_all_v2_fast_paths() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = fixture(hash)?;
        populate_daily_matrix(tmp.path())?;
        let idx = tmp.path().join(".git/index");
        let mut raw = fs::read(&idx)?;
        let last = raw.len() - 1;
        raw[last] ^= 0xff;
        fs::write(&idx, &raw)?;

        for args in [
            vec!["status", "-uno"],
            vec!["diff", "--stat"],
            vec!["diff-files", "--raw"],
            vec!["diff", "--cached", "--stat"],
            vec!["diff-index", "--cached", "HEAD"],
            vec!["add", "-A"],
            vec!["checkout", "-q", "--detach", "HEAD~1"],
        ] {
            let out = rgit(tmp.path(), &args)?;
            assert!(
                !out.status.success(),
                "hash={hash}: rgit {args:?} must reject corrupted index checksum"
            );
        }
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn failpoints_checkout_v4_delta_journal_recovery_and_tamper_rejection() -> Result {
    for hash in ["sha1", "sha256"] {
        let origin = fixture(hash)?;
        populate_daily_matrix(origin.path())?;
        let target = String::from_utf8(git(origin.path(), &["rev-parse", "HEAD~1"])?.stdout)?
            .trim()
            .to_string();

        for cut in [
            "checkout.journal-published",
            "checkout.after-leaf",
            "switch.after-worktree",
            "switch.after-index",
        ] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path().join("repo");
            git(
                origin.path(),
                &[
                    "clone",
                    "-q",
                    origin.path().to_str().ok_or("origin")?,
                    root.to_str().ok_or("root")?,
                ],
            )?;
            settle_index_future(&root)?;
            let idx_len = fs::metadata(root.join(".git/index"))?.len();

            let crashed =
                rgit_subprocess_env(&root, &["checkout", "-q", "--detach", "HEAD~1"], Some(cut))?;
            assert!(
                !crashed.status.success(),
                "hash={hash} cut={cut}: expected crash"
            );
            let journal_path = root.join(".git/checkout-projection.rgit");
            assert!(
                journal_path.exists(),
                "hash={hash} cut={cut}: expected journal on disk"
            );
            let journal = fs::read(&journal_path)?;
            assert!(
                journal.starts_with(b"rgit checkout v4\n"),
                "hash={hash} cut={cut}: expected compact v4 delta journal header, got {:?}",
                &journal[..journal.len().min(24)]
            );
            assert!(
                (journal.len() as u64) * 4 < idx_len * 2,
                "hash={hash} cut={cut}: compact delta journal ({}) should be << 2 * index ({})",
                journal.len(),
                idx_len * 2
            );

            // Clean up fixture-owned stale locks left by hard process abort.
            for lock in [
                "index.lock",
                "HEAD.lock",
                "refs/heads/main.lock",
                "packed-refs.lock",
                "checkout-operation.rgit.lock",
            ] {
                let p = root.join(".git").join(lock);
                if p.exists() {
                    fs::remove_file(p)?;
                }
            }

            // Re-running a write command replays/recovers the v4 delta journal.
            let recovered =
                rgit_subprocess_env(&root, &["checkout", "-q", "--detach", "HEAD~1"], None)?;
            assert!(
                recovered.status.success(),
                "hash={hash} cut={cut}: recovery failed: {}",
                String::from_utf8_lossy(&recovered.stderr)
            );
            assert!(
                !journal_path.exists(),
                "hash={hash} cut={cut}: journal should be cleared after recovery"
            );
            let after_head = String::from_utf8(git(&root, &["rev-parse", "HEAD"])?.stdout)?
                .trim()
                .to_string();
            assert_eq!(
                after_head, target,
                "hash={hash} cut={cut}: expected exact planned target {target}, got {after_head}"
            );
            let recovered_tree = String::from_utf8(git(&root, &["write-tree"])?.stdout)?
                .trim()
                .to_string();
            let target_tree = String::from_utf8(
                git(&root, &["rev-parse", &format!("{target}^{{tree}}")])?.stdout,
            )?
            .trim()
            .to_string();
            assert_eq!(
                recovered_tree, target_tree,
                "hash={hash} cut={cut}: recovered index tree must match target tree"
            );
            assert!(git(&root, &["status", "--porcelain"])?.stdout.is_empty());
            assert!(
                git(&root, &["diff-files", "--name-status"])?
                    .stdout
                    .is_empty()
            );
            git(&root, &["fsck", "--strict", "--no-dangling"])?;
        }

        // Tamper rejection: if `.git/index` is mutated externally after a v4
        // delta journal crash, recovery must refuse rather than silently apply.
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("tamper");
        git(
            origin.path(),
            &[
                "clone",
                "-q",
                origin.path().to_str().ok_or("origin")?,
                root.to_str().ok_or("root")?,
            ],
        )?;
        settle_index_future(&root)?;
        let crashed = rgit_subprocess_env(
            &root,
            &["checkout", "-q", "--detach", "HEAD~1"],
            Some("switch.after-worktree"),
        )?;
        assert!(!crashed.status.success());
        for lock in [
            "index.lock",
            "HEAD.lock",
            "refs/heads/main.lock",
            "packed-refs.lock",
            "checkout-operation.rgit.lock",
        ] {
            let p = root.join(".git").join(lock);
            if p.exists() {
                fs::remove_file(p)?;
            }
        }
        let idx_path = root.join(".git/index");
        let mut raw = fs::read(&idx_path)?;
        raw[16] ^= 0x5a;
        fs::write(&idx_path, &raw)?;
        let refused = rgit_subprocess_env(&root, &["checkout", "-q", "--detach", "HEAD~1"], None)?;
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            !refused.status.success() && !stderr.contains("lock file exists"),
            "hash={hash}: v4 delta journal recovery must reject tampered index (not lock): {stderr}"
        );
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn failpoints_add_all_atomicity_and_recovery() -> Result {
    let tmp = fixture("sha1")?;
    populate_daily_matrix(tmp.path())?;
    let idx_before = fs::read(tmp.path().join(".git/index"))?;
    fs::write(
        tmp.path().join("src/vs/pkg01/sub01/file_0009.ts"),
        "export const dirty = 1;\n",
    )?;
    fs::write(
        tmp.path().join("src/vs/pkg04/sub02/added.ts"),
        "export const added = 1;\n",
    )?;
    fs::remove_file(tmp.path().join("docs/g02/doc_0002.md"))?;

    for cut in ["add.objects-written:error", "add.index-locked:error"] {
        let out = rgit_subprocess_env(tmp.path(), &["add", "-A"], Some(cut))?;
        assert!(!out.status.success(), "add -A with {cut} must fail");
        assert!(
            !tmp.path().join(".git/index.lock").exists(),
            "add -A with {cut} must not leak index.lock"
        );
        assert_eq!(
            fs::read(tmp.path().join(".git/index"))?,
            idx_before,
            "add -A with {cut} must leave index unchanged on failure"
        );
    }

    // Retry without failpoint succeeds cleanly and passes strict fsck.
    let ok = rgit_subprocess_env(tmp.path(), &["add", "-A"], None)?;
    assert!(
        ok.status.success(),
        "retry add -A failed: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let porcelain = String::from_utf8(git(tmp.path(), &["status", "--porcelain=v1"])?.stdout)?;
    assert!(porcelain.contains("M  src/vs/pkg01/sub01/file_0009.ts"));
    assert!(porcelain.contains("A  src/vs/pkg04/sub02/added.ts"));
    assert!(porcelain.contains("D  docs/g02/doc_0002.md"));
    git(tmp.path(), &["fsck", "--strict", "--no-dangling"])?;
    Ok(())
}
