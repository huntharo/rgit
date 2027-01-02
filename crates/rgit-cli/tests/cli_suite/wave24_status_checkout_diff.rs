//! Wave 24 Lane 2 (`PWR-1329`) black-box C Git differential parity (SHA-1 &
//! SHA-256) and `--features failpoints` crash-recovery coverage for parallel
//! `status -uno`/`-uall`, `diff --stat`, and distant `checkout`/`switch`.
use crate::support::{Result, fixture, git, rgit, same_subprocess};
use std::fs;
use std::path::Path;

fn rgit_ok(root: &Path, args: &[&str]) -> Result {
    let out = rgit(root, args)?;
    assert!(
        out.status.success(),
        "rgit {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

/// Dual-hash (SHA-1 & SHA-256) differential parity against black-box C Git
/// covering deep multi-level trees (>=600 files so parallel stat + single-pass
/// walk + empty-dir pruning activate), dirty/clean/untracked files, symlinks,
/// CRLF `.gitattributes`, submodules, and sparse-checkout cone mode.
#[test]
fn dual_hash_status_diff_parity_matrix() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = fixture(hash)?;
        let root = tmp.path();

        // Create a tiny local submodule repository with matching hash format.
        let sub_src = tempfile::tempdir()?;
        git(
            sub_src.path(),
            &["init", "-q", "-b", "main", "--object-format", hash],
        )?;
        fs::write(sub_src.path().join("sub.txt"), "submodule v1\n")?;
        git(sub_src.path(), &["add", "."])?;
        git(sub_src.path(), &["commit", "-qm", "sub init"])?;

        fs::write(root.join(".gitattributes"), "*.crlf text eol=crlf\n")?;
        fs::write(root.join(".gitignore"), "*.ign\nignored_dir/\n")?;
        fs::write(root.join("doc.crlf"), b"hello\r\nworld\r\n")?;
        for i in 0..160 {
            let bucket = (b'a' + (i % 8) as u8) as char;
            let leaf = root.join(format!("manifests/{bucket}/Org{i:03}/App{i:03}/1.0"));
            fs::create_dir_all(&leaf)?;
            for name in ["a.yaml", "b.yaml", "c.yaml", "d.yaml"] {
                fs::write(leaf.join(name), format!("id: {i}/{name}\n"))?;
            }
        }
        // Interleaved parent files + subdirectories (vscode shape).
        for i in 0..20 {
            let d = root.join(format!("src/pkg{i:02}"));
            fs::create_dir_all(d.join("inner"))?;
            fs::write(d.join("a.ts"), "export const a = 1;\n")?;
            fs::write(d.join("inner/b.ts"), "export const b = 2;\n")?;
            fs::write(d.join("z.ts"), "export const z = 3;\n")?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            fs::write(root.join("script.sh"), "#!/bin/sh\necho hi\n")?;
            fs::set_permissions(root.join("script.sh"), fs::Permissions::from_mode(0o755))?;
            symlink("doc.crlf", root.join("tracked-link"))?;
        }
        git(root, &["add", "."])?;
        git(
            root,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                sub_src.path().to_str().ok_or("sub path")?,
                "mods/sub",
            ],
        )?;
        git(root, &["commit", "-qm", "full matrix base"])?;

        // Clean parity across status & diff --stat.
        for args in [
            vec!["status", "-uno"],
            vec!["status", "--porcelain=v1", "-uno"],
            vec!["status", "--porcelain=v1", "-uall"],
            vec!["status", "--porcelain=v2", "-uno"],
            vec!["status", "--porcelain=v2", "-uall"],
            vec!["diff", "--stat"],
        ] {
            same_subprocess(root, &args)?;
        }

        // Introduce dirty regular file, deleted file, CRLF edit, exec-bit flip,
        // symlink target change, submodule dirt, ignored file, and deep untracked file.
        fs::write(
            root.join("manifests/a/Org000/App000/1.0/a.yaml"),
            "id: modified\n",
        )?;
        fs::remove_file(root.join("manifests/b/Org001/App001/1.0/b.yaml"))?;
        fs::write(root.join("doc.crlf"), b"hello\r\nchanged\r\n")?;
        fs::write(root.join("src/pkg05/z.ts"), "export const z = 99;\n")?;
        fs::write(
            root.join("manifests/c/Org002/App002/1.0/new.txt"),
            "untracked leaf\n",
        )?;
        fs::write(root.join("skip.ign"), "ignored\n")?;
        fs::create_dir_all(root.join("ignored_dir"))?;
        fs::write(root.join("ignored_dir/x"), "ignored dir\n")?;
        fs::write(root.join("mods/sub/sub.txt"), "submodule dirty\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            fs::set_permissions(root.join("script.sh"), fs::Permissions::from_mode(0o644))?;
            fs::remove_file(root.join("tracked-link"))?;
            symlink("src/pkg00/a.ts", root.join("tracked-link"))?;
            symlink("does-not-exist", root.join("dangling-link"))?;
        }

        for args in [
            vec!["status", "-uno"],
            vec!["status", "--porcelain=v1", "-uno"],
            vec!["status", "--porcelain=v1", "-uall"],
            vec!["status", "--porcelain=v2", "-uno"],
            vec!["status", "--porcelain=v2", "-uall"],
            vec!["diff", "--stat"],
        ] {
            same_subprocess(root, &args)?;
        }

        // Clean up worktree, enable sparse-checkout cone mode, and re-verify parity.
        git(root, &["-C", "mods/sub", "checkout", "-q", "--", "sub.txt"])?;
        git(root, &["checkout", "-q", "--", "."])?;
        fs::remove_file(root.join("manifests/c/Org002/App002/1.0/new.txt"))?;
        fs::remove_file(root.join("skip.ign"))?;
        fs::remove_dir_all(root.join("ignored_dir"))?;
        #[cfg(unix)]
        let _ = fs::remove_file(root.join("dangling-link"));

        git(root, &["sparse-checkout", "init", "--cone"])?;
        git(root, &["sparse-checkout", "set", "src"])?;
        fs::write(root.join("src/pkg01/a.ts"), "export const a = 42;\n")?;
        for args in [
            vec!["status", "--porcelain=v1", "-uno"],
            vec!["status", "--porcelain=v1", "-uall"],
            vec!["diff", "--stat"],
        ] {
            same_subprocess(root, &args)?;
        }
    }
    Ok(())
}

/// Verify local AND `--shared` alternate-ODB distant checkouts across SHA-1 and
/// SHA-256 produce raw-clean C Git indexes (`git diff-files` empty) and clean `fsck`.
#[test]
fn shared_and_local_distant_checkout_dual_hash_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let origin = fixture(hash)?;
        let root = origin.path();
        fs::write(root.join(".gitattributes"), "*.crlf text eol=crlf\n")?;
        for i in 0..400 {
            let d = root.join(format!("mod{:02}/sub{:02}", i % 10, (i / 10) % 4));
            fs::create_dir_all(&d)?;
            fs::write(d.join(format!("f{i:03}.txt")), format!("v1 payload {i}\n"))?;
        }
        fs::write(root.join("line.crlf"), b"a\r\nb\r\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            fs::write(root.join("tool.sh"), "#!/bin/sh\necho 1\n")?;
            fs::set_permissions(root.join("tool.sh"), fs::Permissions::from_mode(0o755))?;
            symlink("line.crlf", root.join("sym"))?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "v1"])?;
        git(root, &["checkout", "-qb", "distant"])?;
        for i in 0..400 {
            let d = root.join(format!("mod{:02}/sub{:02}", i % 10, (i / 10) % 4));
            if i % 4 == 0 {
                fs::remove_file(d.join(format!("f{i:03}.txt")))?;
                fs::write(d.join(format!("added{i:03}.txt")), format!("new {i}\n"))?;
            } else {
                fs::write(d.join(format!("f{i:03}.txt")), format!("v2 payload {i}\n"))?;
            }
        }
        fs::write(root.join("line.crlf"), b"a\r\nc\r\nd\r\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            fs::write(root.join("tool.sh"), "#!/bin/sh\necho 2\n")?;
            fs::set_permissions(root.join("tool.sh"), fs::Permissions::from_mode(0o644))?;
            fs::remove_file(root.join("sym"))?;
            symlink("tool.sh", root.join("sym"))?;
        }
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-qm", "v2"])?;
        git(root, &["checkout", "-q", "main"])?;
        git(root, &["gc", "-q", "--aggressive"])?;

        for shared in [false, true] {
            let clone = tempfile::tempdir()?;
            let mut clone_args = vec!["clone", "-q"];
            if shared {
                clone_args.push("--shared");
            }
            let src_str = root.to_str().ok_or("origin path")?;
            let dst_str = clone.path().to_str().ok_or("clone path")?;
            clone_args.extend([src_str, dst_str]);
            git(root, &clone_args)?;

            rgit_ok(clone.path(), &["checkout", "-q", "distant"])?;
            assert!(
                git(clone.path(), &["diff-files", "--name-status"])?
                    .stdout
                    .is_empty(),
                "{hash} shared={shared}: stale rows after checkout distant"
            );
            assert!(
                git(clone.path(), &["status", "--porcelain"])?
                    .stdout
                    .is_empty()
            );
            git(clone.path(), &["fsck", "--strict", "--no-dangling"])?;

            rgit_ok(clone.path(), &["switch", "-q", "main"])?;
            assert!(
                git(clone.path(), &["diff-files", "--name-status"])?
                    .stdout
                    .is_empty(),
                "{hash} shared={shared}: stale rows after switch main"
            );
            assert!(
                git(clone.path(), &["status", "--porcelain"])?
                    .stdout
                    .is_empty()
            );
            git(clone.path(), &["fsck", "--strict", "--no-dangling"])?;
        }
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn checkout_and_switch_failpoint_recovery_and_fsck() -> Result {
    use crate::support::rgit_subprocess;
    let make_repo = || -> Result<tempfile::TempDir> {
        let tmp = fixture("sha1")?;
        let root = tmp.path();
        for i in 0..280 {
            let d = root.join(format!("g{:02}", i % 10));
            fs::create_dir_all(&d)?;
            fs::write(d.join(format!("f{i:03}.txt")), format!("base {i}\n"))?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;
        git(root, &["checkout", "-qb", "side"])?;
        for i in 0..280 {
            let d = root.join(format!("g{:02}", i % 10));
            if i % 5 == 0 {
                fs::remove_file(d.join(format!("f{i:03}.txt")))?;
                fs::write(d.join(format!("new{i:03}.txt")), format!("added {i}\n"))?;
            } else {
                fs::write(d.join(format!("f{i:03}.txt")), format!("side {i}\n"))?;
            }
        }
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-qm", "side"])?;
        git(root, &["checkout", "-q", "main"])?;
        Ok(tmp)
    };

    let has_temp_files = |root: &Path| -> Result<bool> {
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let path = entry.path();
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with(".rgit-checkout-")
            {
                return Ok(true);
            }
            if path.is_dir() && entry.file_name() != ".git" {
                for sub in fs::read_dir(&path)? {
                    if sub?
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".rgit-checkout-")
                    {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    };

    for (cmd, cut) in [
        (&["checkout", "side"][..], "switch.before-worktree:error"),
        (&["switch", "side"][..], "switch.before-worktree:error"),
        (&["checkout", "side"][..], "switch.after-worktree:error"),
        (&["switch", "side"][..], "switch.after-index:error"),
    ] {
        let tmp = make_repo()?;
        let root = tmp.path();
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
            .arg("-C")
            .arg(root)
            .args(cmd)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
            .env("RGIT_FAILPOINT", cut)
            .output()?;
        assert!(!out.status.success(), "{cmd:?} with {cut} must fail");
        assert!(
            !root.join(".git/index.lock").exists(),
            "{cmd:?} with {cut} leaked index.lock"
        );
        assert!(
            !has_temp_files(root)?,
            "{cmd:?} with {cut} leaked temp checkout files"
        );

        if cut == "switch.before-worktree:error" {
            // Nothing was mutated before worktree publication began.
            assert_eq!(
                String::from_utf8(git(root, &["symbolic-ref", "--short", "HEAD"])?.stdout)?.trim(),
                "main"
            );
            assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
            // Clean retry immediately succeeds.
            let retry = rgit_subprocess(root, cmd)?;
            assert!(
                retry.status.success(),
                "retry after {cut} failed: {}",
                String::from_utf8_lossy(&retry.stderr)
            );
        } else {
            // Recovery via `rgit reset --hard side` settles worktree + index cleanly.
            let recover = rgit_subprocess(root, &["reset", "--hard", "side"])?;
            assert!(
                recover.status.success(),
                "recovery after {cut} failed: {}",
                String::from_utf8_lossy(&recover.stderr)
            );
        }
        assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
        assert!(
            git(root, &["diff-files", "--name-status"])?
                .stdout
                .is_empty()
        );
        git(root, &["fsck", "--strict", "--no-dangling"])?;
    }
    Ok(())
}
