//! End-to-end CLI parity, config precedence, and fail-closed error handling
//! for `core.fsync`, `core.fsyncMethod`, and deprecated `core.fsyncObjectFiles`
//! (PWR-987).

use crate::support::{Result, git, git_command, rgit, rgit_subprocess};
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::tempdir;

fn rgit_cmd(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.arg("-C")
        .arg(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS");
    cmd
}

#[test]
fn cli_core_fsync_precedence_and_fail_closed_recovery() -> Result {
    let dir = tempdir()?;
    let root = dir.path();
    let global_cfg = root.join("global.gitconfig");
    fs::write(
        &global_cfg,
        "[core]\n\tfsync = all\n\tfsyncMethod = batch\n",
    )?;

    git(root, &["init", "-qb", "main"])?;
    fs::write(root.join("a.txt"), "hello\n")?;
    git(root, &["add", "a.txt"])?;
    git(root, &["commit", "-qm", "init"])?;

    // 1. Global -> local -> env (GIT_CONFIG_COUNT) -> CLI `-c` precedence
    //    observed via debug write trace (real subprocess).
    #[cfg(debug_assertions)]
    {
        fs::write(root.join("a.txt"), "from-global\n")?;
        let out = rgit_cmd(root)
            .env("GIT_CONFIG_GLOBAL", &global_cfg)
            .env("RGIT_TEST_TRACE_WRITES", "1")
            .args(["add", "a.txt"])
            .output()?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("handoff loose-object") && stderr.contains("handoff index"),
            "global core.fsync=all must activate loose-object + index syncs: {stderr}"
        );

        // Local overrides global -> core.fsync=none produces 0 handoff/flush/dir-sync.
        git(root, &["config", "core.fsync", "none"])?;
        fs::write(root.join("a.txt"), "from-local-none\n")?;
        let out = rgit_cmd(root)
            .env("GIT_CONFIG_GLOBAL", &global_cfg)
            .env("RGIT_TEST_TRACE_WRITES", "1")
            .args(["add", "a.txt"])
            .output()?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("handoff ")
                && !stderr.contains("flush ")
                && !stderr.contains("dir-sync "),
            "local core.fsync=none must override global: {stderr}"
        );

        // GIT_CONFIG_* env overrides local -> re-enables index sync.
        fs::write(root.join("a.txt"), "from-env\n")?;
        let out = rgit_cmd(root)
            .env("GIT_CONFIG_GLOBAL", &global_cfg)
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "core.fsync")
            .env("GIT_CONFIG_VALUE_0", "none,index")
            .env("RGIT_TEST_TRACE_WRITES", "1")
            .args(["add", "a.txt"])
            .output()?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("handoff index") && !stderr.contains("handoff loose-object"),
            "env GIT_CONFIG_* must override local: {stderr}"
        );

        // CLI `-c` overrides env -> back to none.
        fs::write(root.join("a.txt"), "from-cli\n")?;
        let out = rgit_cmd(root)
            .env("GIT_CONFIG_GLOBAL", &global_cfg)
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "core.fsync")
            .env("GIT_CONFIG_VALUE_0", "all")
            .env("RGIT_TEST_TRACE_WRITES", "1")
            .args(["-c", "core.fsync=none", "add", "a.txt"])
            .output()?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("handoff ")
                && !stderr.contains("flush ")
                && !stderr.contains("dir-sync "),
            "CLI -c core.fsync=none must override env: {stderr}"
        );

        // Deprecated core.fsyncObjectFiles=true activates loose-object when core.fsync is unset.
        git(root, &["config", "--unset", "core.fsync"])?;
        git(root, &["config", "core.fsyncObjectFiles", "true"])?;
        fs::write(root.join("a.txt"), "from-deprecated\n")?;
        let out = rgit_cmd(root)
            .env("GIT_CONFIG_GLOBAL", root.join("no-global"))
            .env("RGIT_TEST_TRACE_WRITES", "1")
            .args(["add", "a.txt"])
            .output()?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("handoff loose-object") && !stderr.contains("handoff index"),
            "core.fsyncObjectFiles=true must enable loose-object only: {stderr}"
        );
        git(root, &["config", "--unset", "core.fsyncObjectFiles"])?;
    }

    // 2. Invalid core.fsync* config fails closed (exit 128) on normal commands,
    //    while `rgit config --get` / `--unset` still succeeds (exit 0) to repair it,
    //    matching black-box C Git for invalid core.fsyncObjectFiles.
    for (key, bad_val) in [
        ("core.fsync", "not-a-component"),
        ("core.fsyncMethod", "not-a-method"),
        ("core.fsyncObjectFiles", "not-a-bool"),
    ] {
        git(root, &["config", key, bad_val])?;

        // Normal commands fail closed with exit 128.
        for args in [&["status"][..], &["rev-parse", "HEAD"][..]] {
            let out = rgit_subprocess(root, args)?;
            assert_eq!(
                out.status.code(),
                Some(128),
                "{key}={bad_val} {args:?} must fail closed with 128: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        // Compare C Git recovery parity for invalid boolean core.fsyncObjectFiles.
        if key == "core.fsyncObjectFiles" {
            let git_status = git_command(root).args(["status"]).output()?;
            assert_eq!(git_status.status.code(), Some(128));
            let git_cfg = git_command(root).args(["config", "--get", key]).output()?;
            assert!(git_cfg.status.success());
        }

        // `rgit config --get` and `--unset` allow inspection & recovery.
        let get = rgit_subprocess(root, &["config", "--get", key])?;
        assert!(
            get.status.success(),
            "rgit config --get {key} must succeed on broken config: {}",
            String::from_utf8_lossy(&get.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&get.stdout).trim(), bad_val);

        let unset = rgit_subprocess(root, &["config", "--unset", key])?;
        assert!(
            unset.status.success(),
            "rgit config --unset {key} must recover broken config: {}",
            String::from_utf8_lossy(&unset.stderr)
        );

        let status = rgit(root, &["status"])?;
        assert!(status.status.success());
    }

    Ok(())
}

#[test]
fn cli_core_fsync_workflows_interoperate_with_c_git_across_formats() -> Result {
    let layouts: &[(&str, &[&str])] = &[
        ("sha1-files", &["init", "-qb", "main"]),
        (
            "sha256-files",
            &["init", "-qb", "main", "--object-format=sha256"],
        ),
        (
            "sha1-reftable",
            &["init", "-qb", "main", "--ref-format=reftable"],
        ),
    ];
    let profiles: &[(&str, &[&str])] = &[
        ("default", &[]),
        ("none", &["-c", "core.fsync=none"]),
        (
            "all-fsync",
            &["-c", "core.fsync=all", "-c", "core.fsyncMethod=fsync"],
        ),
        (
            "all-batch",
            &["-c", "core.fsync=all", "-c", "core.fsyncMethod=batch"],
        ),
        (
            "all-full",
            &["-c", "core.fsync=all", "-c", "core.fsyncMethod=full"],
        ),
    ];

    for &(layout_name, init_args) in layouts {
        for &(profile_name, cfg_args) in profiles {
            let dir = tempdir()?;
            let root = dir.path();
            git(root, init_args)?;
            git(root, &["config", "user.name", "Test"])?;
            git(root, &["config", "user.email", "test@example.invalid"])?;
            fs::write(root.join("base.txt"), "base\n")?;
            git(root, &["add", "base.txt"])?;
            git(root, &["commit", "-qm", "base"])?;
            git(root, &["branch", "side"])?;

            let run = |args: &[&str]| -> Result {
                let mut full = Vec::with_capacity(cfg_args.len() + args.len());
                full.extend_from_slice(cfg_args);
                full.extend_from_slice(args);
                let out = rgit(root, &full)?;
                assert!(
                    out.status.success(),
                    "{layout_name}/{profile_name} {full:?} failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                Ok(())
            };

            fs::write(
                root.join("f.txt"),
                format!("{layout_name}-{profile_name}\n"),
            )?;
            run(&["add", "f.txt"])?;
            run(&["commit", "-m", "main edit"])?;
            run(&["branch", "topic"])?;
            run(&["tag", "-a", "v1", "-m", "release"])?;
            run(&["checkout", "side"])?;
            fs::write(root.join("side.txt"), "side\n")?;
            run(&["add", "side.txt"])?;
            run(&["commit", "-m", "side edit"])?;
            run(&["checkout", "main"])?;
            run(&["merge", "--no-ff", "-m", "merge side", "side"])?;
            run(&["repack", "-ad"])?;
            run(&["commit-graph", "write", "--reachable"])?;

            // Black-box C Git validates the resulting repository completely.
            git(root, &["fsck", "--strict", "--no-dangling"])?;
            let status = git(root, &["status", "--porcelain"])?;
            assert!(
                status.stdout.is_empty(),
                "{layout_name}/{profile_name} dirty after workflow: {}",
                String::from_utf8_lossy(&status.stdout)
            );
        }
    }
    Ok(())
}
