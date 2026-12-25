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

    // 3. Review regressions:
    //    (a) `rgit config --worktree --unset` and `rgit config --add` recover
    //        from malformed core.fsync* entries (Finding 1).
    git(root, &["config", "extensions.worktreeConfig", "true"])?;
    git(root, &["config", "--worktree", "core.fsync", "bogus"])?;
    let add_recover = rgit_subprocess(root, &["config", "--add", "core.fsync", "none"])?;
    assert!(
        add_recover.status.success(),
        "rgit config --add must tolerate malformed fsync config: {}",
        String::from_utf8_lossy(&add_recover.stderr)
    );
    let wt_unset = rgit_subprocess(root, &["config", "--worktree", "--unset", "core.fsync"])?;
    assert!(
        wt_unset.status.success(),
        "rgit config --worktree --unset must recover malformed worktree fsync config: {}",
        String::from_utf8_lossy(&wt_unset.stderr)
    );
    git(root, &["config", "--unset-all", "core.fsync"])?;
    assert!(rgit(root, &["status"])?.status.success());

    //    (b) `rgit checkout <branch>` honors repository-local `core.fsync=all`
    //        and overrides global `core.fsync=all` with local `core.fsync=none`
    //        (Finding 2), and `worktree lock`/`unlock` honors local `core.fsync=all`
    //        (Finding 3).
    #[cfg(debug_assertions)]
    {
        git(root, &["branch", "side"])?;
        git(root, &["config", "core.fsync", "all"])?;
        let out = rgit_cmd(root)
            .env("GIT_CONFIG_GLOBAL", root.join("no-global"))
            .env("RGIT_TEST_TRACE_WRITES", "1")
            .args(["checkout", "side"])
            .output()?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("handoff reference") && stderr.contains("handoff index"),
            "checkout <branch> must honor repo-local core.fsync=all: {stderr}"
        );

        git(root, &["config", "core.fsync", "none"])?;
        let out = rgit_cmd(root)
            .env("GIT_CONFIG_GLOBAL", &global_cfg)
            .env("RGIT_TEST_TRACE_WRITES", "1")
            .args(["checkout", "main"])
            .output()?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("handoff ") && !stderr.contains("flush "),
            "local core.fsync=none must override global core.fsync=all on checkout: {stderr}"
        );

        // Linked worktree lock/unlock honors repo-local core.fsync=all.
        let wt_path = dir.path().join("linked-wt");
        let wt_str = wt_path.to_str().ok_or("non-utf8 worktree path")?;
        git(root, &["worktree", "add", "-q", wt_str, "side"])?;
        git(root, &["config", "core.fsync", "all"])?;
        let out = rgit_cmd(root)
            .env("GIT_CONFIG_GLOBAL", root.join("no-global"))
            .env("RGIT_TEST_TRACE_WRITES", "1")
            .args(["worktree", "lock", wt_str])
            .output()?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        if cfg!(unix) {
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("dir-sync reference"),
                "worktree lock must honor repo-local core.fsync=all on Unix: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        } else {
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("handoff reference"),
                "worktree lock must honor repo-local core.fsync=all: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let out = rgit_cmd(root)
            .env("GIT_CONFIG_GLOBAL", root.join("no-global"))
            .args(["worktree", "unlock", wt_str])
            .output()?;
        assert!(out.status.success());
        git(root, &["worktree", "remove", wt_str])?;
        git(root, &["config", "--unset", "core.fsync"])?;
    }

    //    (c) `[include]` in `.git/config`, `[includeIf "gitdir:..."]` in global
    //        config, and malformed global config on `rgit init` (Finding 4).
    #[cfg(debug_assertions)]
    {
        let extra_cfg = root.join(".git/extra-fsync.cfg");
        fs::write(&extra_cfg, "[core]\n\tfsync = all\n")?;
        git(root, &["config", "include.path", "extra-fsync.cfg"])?;
        fs::write(root.join("a.txt"), "via-local-include\n")?;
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
            stderr.contains("handoff loose-object") && stderr.contains("handoff index"),
            "local [include] setting core.fsync=all must take effect: {stderr}"
        );
        git(root, &["config", "--unset", "include.path"])?;

        let inc_target = root.join("cond-fsync.gitconfig");
        fs::write(&inc_target, "[core]\n\tfsync = all\n")?;
        let cond_global = root.join("cond-global.gitconfig");
        let canonical_root = fs::canonicalize(root)?.to_string_lossy().replace('\\', "/");
        let inc_path = inc_target.to_string_lossy().replace('\\', "/");
        fs::write(
            &cond_global,
            format!("[includeIf \"gitdir:{canonical_root}/\"]\n\tpath = {inc_path}\n"),
        )?;
        fs::write(root.join("a.txt"), "via-global-includeif\n")?;
        let out = rgit_cmd(root)
            .env("GIT_CONFIG_GLOBAL", &cond_global)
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
            "global [includeIf gitdir:] setting core.fsync=all must take effect: {stderr}"
        );
    }

    // Malformed GIT_CONFIG_GLOBAL must fail closed on `rgit init`.
    let broken_global = dir.path().join("broken-global.gitconfig");
    fs::write(&broken_global, "[core\n\tfsync = all\n")?;
    let init_target = dir.path().join("init-fail-closed");
    let init_str = init_target.to_str().ok_or("non-utf8 init path")?;
    let out = rgit_cmd(dir.path())
        .env("GIT_CONFIG_GLOBAL", &broken_global)
        .args(["init", init_str])
        .output()?;
    assert!(
        !out.status.success(),
        "rgit init must fail closed on malformed global config"
    );
    assert!(
        !init_target.join(".git").exists(),
        "rgit init must not create repository when global config fails to parse"
    );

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
