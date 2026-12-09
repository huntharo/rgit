//! Public Git CLI oracle for config ordering and operator-owned extensions.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::{
    ffi::OsStr,
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
};

use support::{Result, git_command};

fn both(root: &Path, rgit: bool) -> Command {
    let mut cmd = if rgit {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
        cmd.arg("-C").arg(root);
        cmd
    } else {
        git_command(root)
    };
    cmd.current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global"))
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
    cmd
}

fn ok(cmd: &mut Command) -> Result<Output> {
    let output = cmd.output()?;
    assert!(
        output.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn initialize(path: &Path, hash: &str, storage: &str) -> Result {
    fs::create_dir(path)?;
    ok(both(path, false).args([
        "init",
        "-b",
        "group/main",
        "--object-format",
        hash,
        "--ref-format",
        storage,
    ]))?;
    Ok(())
}

fn script(path: &Path, body: &str) -> Result {
    fs::write(path, format!("#!/bin/sh\n{body}\n"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[test]
fn hierarchy_and_conditions_match_git_across_backends() -> Result {
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    for hash in ["sha1", "sha256"] {
        for storage in ["files", "reftable"] {
            let repo = base.join(format!("{hash}-{storage}"));
            initialize(&repo, hash, storage)?;
            ok(both(&repo, false).args(["config", "extensions.worktreeConfig", "true"]))?;
            ok(both(&repo, false).args([
                "config",
                "remote.origin.url",
                "https://example.invalid/team/repo",
            ]))?;
            ok(both(&repo, false).args(["config", "test.order", "local"]))?;
            ok(both(&repo, false).args(["config", "--worktree", "test.order", "worktree"]))?;
            let fixtures = [
                ("sys", "[test]\norder = system\n"),
                ("xdg/git/config", "[test]\norder = xdg\n"),
                (
                    ".gitconfig",
                    "[test]\norder = home\n[include]\npath = ~/part\n[includeIf \"gitdir:./.git\"]\npath = relative\n[includeIf \"gitdir:**/.git\"]\npath = exact\n[includeIf \"gitdir/i:**/.GIT\"]\npath = folded\n[includeIf \"onbranch:group/\"]\npath = branch\n[includeIf \"hasconfig:remote.*.url:https://example.invalid/**\"]\npath = url\n",
                ),
                ("part", "[test]\norder = include\n"),
                ("relative", "[test]\norder = relative\n"),
                ("exact", "[test]\norder = exact\n"),
                ("folded", "[test]\norder = folded\n"),
                ("branch", "[test]\norder = branch\n"),
                ("url", "[test]\norder = url\n"),
            ];
            fs::create_dir_all(repo.join("xdg/git"))?;
            for (path, value) in fixtures {
                fs::write(repo.join(path), value)?;
            }
            let run = |rgit, flags: &[&str]| -> Result<Output> {
                ok(both(&repo, rgit)
                    .env_remove("GIT_CONFIG_GLOBAL")
                    .env("GIT_CONFIG_NOSYSTEM", "0")
                    .env("GIT_CONFIG_SYSTEM", repo.join("sys"))
                    .env("HOME", &repo)
                    .env("XDG_CONFIG_HOME", repo.join("xdg"))
                    .env("GIT_CONFIG_COUNT", "1")
                    .env("GIT_CONFIG_KEY_0", "test.order")
                    .env("GIT_CONFIG_VALUE_0", "count")
                    .env("GIT_CONFIG_PARAMETERS", "'test.order'='para'\\''meters'")
                    .args(["-c", "test.order=cli", "config"])
                    .args(flags))
            };
            let result = run(true, &["--get-all", "test.order"])?;
            assert_eq!(result.stdout, b"system\nxdg\nhome\ninclude\nrelative\nexact\nfolded\nbranch\nurl\nlocal\nworktree\ncount\npara'meters\ncli\n");
            for flags in [
                vec!["--show-origin", "--show-scope", "--get-all", "test.order"],
                vec!["--global", "--includes", "--get-all", "test.order"],
                vec!["--worktree", "--show-scope", "--get-all", "test.order"],
                vec!["--no-includes", "--get-all", "test.order"],
            ] {
                assert_eq!(
                    run(true, &flags)?.stdout,
                    run(false, &flags)?.stdout,
                    "{flags:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn config_includes_enforce_depth_and_reject_remote_url_feedback() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let repo = root.join("repo");
    initialize(&repo, "sha1", "files")?;
    let config = root.join("depth0");
    for depth in 0..10 {
        fs::write(
            root.join(format!("depth{depth}")),
            format!("[include]\npath = depth{}\n", depth + 1),
        )?;
    }
    fs::write(root.join("depth10"), "[test]\nanswer = yes\n")?;
    let run = |rgit| {
        both(&repo, rgit)
            .env("GIT_CONFIG_GLOBAL", &config)
            .args(["config", "--get", "test.answer"])
            .output()
    };
    assert_eq!(run(true)?.stdout, run(false)?.stdout);
    assert_eq!(run(true)?.stdout, b"yes\n");
    for invalid in ["depth11", "depth0"] {
        fs::write(
            root.join("depth10"),
            format!("[include]\npath = {invalid}\n"),
        )?;
        fs::write(root.join("depth11"), "[test]\nanswer = no\n")?;
        assert!(!run(true)?.status.success());
        assert!(!run(false)?.status.success());
    }
    fs::write(
        &config,
        "[includeIf \"hasconfig:remote.*.url:https://example.invalid/**\"]\npath = depth1\n[test]\nanswer = yes\n",
    )?;
    fs::write(root.join("depth1"), "[include]\npath = depth2\n")?;
    fs::write(
        root.join("depth2"),
        "[remote \"other\"]\nurl = https://example.invalid/new\n",
    )?;
    ok(both(&repo, false).args(["config", "remote.origin.url", "https://example.invalid/old"]))?;
    assert!(!run(true)?.status.success());
    assert!(!run(false)?.status.success());
    Ok(())
}

#[test]
fn plugins_aliases_and_commit_hooks_respect_argv_and_verification() -> Result {
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    for hash in ["sha1", "sha256"] {
        for storage in ["files", "reftable"] {
            let repo = base.join(format!("{hash}-{storage}"));
            initialize(&repo, hash, storage)?;
            let plugins = repo.join("plugins");
            let cwd = repo.join("sub");
            fs::create_dir(&plugins)?;
            fs::create_dir(&cwd)?;
            script(
                &plugins.join("git-demo"),
                "printf 'git:%s\\n' \"$@\"; exit 37",
            )?;
            script(
                &plugins.join("rgit-demo"),
                "printf 'rgit:%s\\n' \"$@\"; exit 38",
            )?;
            let run = |args: &[&str]| {
                both(&cwd, true)
                    .env("GIT_EXEC_PATH", &plugins)
                    .args(args)
                    .output()
            };
            let output = run(&["demo", "a b"])?;
            assert_eq!(
                (output.status.code(), output.stdout.as_slice()),
                (Some(38), b"rgit:a b\n".as_slice())
            );
            fs::remove_file(plugins.join("rgit-demo"))?;
            let output = run(&["demo", "a b"])?;
            assert_eq!(
                (output.status.code(), output.stdout.as_slice()),
                (Some(37), b"git:a b\n".as_slice())
            );
            let alias = "alias.demo2=demo 'value with spaces'";
            let output = run(&["-c", alias, "demo2", "literal"])?;
            assert_eq!(output.stdout, b"git:value with spaces\ngit:literal\n");
            let shell_alias = "alias.demo3=!printf '%s|%s\\n' \"$GIT_PREFIX\"";
            assert_eq!(
                run(&["-c", shell_alias, "demo3", "a b"])?.stdout,
                b"sub/|a b\n"
            );
            assert!(!run(&["-c", "alias.loop=loop", "loop"])?.status.success());
            assert!(!run(&["../demo"])?.status.success());
            let hooks = repo.join("custom-hooks");
            fs::create_dir(&hooks)?;
            script(&hooks.join("pre-commit"), "exit 9")?;
            script(
                &hooks.join("prepare-commit-msg"),
                "test \"$2\" = message && echo 'edited' > \"$1\"",
            )?;
            script(&hooks.join("commit-msg"), "exit 10")?;
            script(&hooks.join("post-commit"), "echo yes > post-commit-ran")?;
            let command = |rgit| {
                let mut cmd = both(&repo, rgit);
                cmd.args([
                    "-c",
                    "core.hooksPath=custom-hooks",
                    "commit",
                    "--allow-empty",
                    "-m",
                    "initial",
                ]);
                cmd
            };
            assert!(!command(true).output()?.status.success());
            assert!(!repo.join("post-commit-ran").exists());
            ok(command(true).arg("--no-verify"))?;
            let actual = ok(both(&repo, false).args(["log", "-1", "--format=%s"]))?.stdout;
            assert_eq!(actual, b"edited\n");
            assert_eq!(fs::read(repo.join("post-commit-ran"))?, b"yes\n");
            ok(both(&repo, false).args(["fsck", "--strict"]))?;
        }
    }
    Ok(())
}

#[test]
fn repository_settings_cannot_grant_execution_trust_to_a_git_pointer() -> Result {
    let temp = tempfile::tempdir()?;
    let repo = temp.path().join("separate");
    let gitdir = temp.path().join("metadata");
    fs::create_dir(&repo)?;
    ok(both(&repo, false).args([
        OsStr::new("init"),
        OsStr::new("--separate-git-dir"),
        gitdir.as_os_str(),
    ]))?;
    fs::write(gitdir.join("config"), b"[core]\nrepositoryformatversion=0\n[alias]\nexample=!echo launched\n[safe]\ndirectory=*\n")?;
    let rejected = both(&repo, true).arg("example").output()?;
    assert!(!rejected.status.success());
    assert!(rejected.stdout.is_empty());
    let safe = format!("safe.directory={}", repo.canonicalize()?.display());
    let accepted = ok(both(&repo, true).args(["-c", &safe, "example"]))?;
    assert_eq!(accepted.stdout, b"launched\n");
    Ok(())
}

#[test]
fn pre_push_and_post_checkout_use_native_ref_ids() -> Result {
    let temp = tempfile::tempdir()?;
    let repo = temp.path().join("repo");
    initialize(&repo, "sha256", "files")?;
    ok(both(&repo, false).args(["commit", "--allow-empty", "-m", "first"]))?;
    let id = ok(both(&repo, false).args(["rev-parse", "HEAD"]))?.stdout;
    let id = std::str::from_utf8(&id)?.trim();
    let hooks = repo.join(".git/hooks");
    script(
        &hooks.join("post-checkout"),
        "printf '%s\\n' \"$*\" > checkout-hook",
    )?;
    ok(both(&repo, true).args(["checkout", "-b", "target"]))?;
    assert_eq!(
        fs::read_to_string(repo.join("checkout-hook"))?,
        format!("{id} {id} 1\n")
    );

    let receiver = temp.path().join("receiver.git");
    fs::create_dir(&receiver)?;
    ok(both(&receiver, false).args(["init", "--bare", "--object-format=sha256"]))?;
    script(
        &hooks.join("pre-push"),
        "printf '%s\\n' \"$*\" > push-hook; cat >> push-hook; exit 1",
    )?;
    let push = |skip| {
        let mut cmd = both(&repo, true);
        cmd.arg("push");
        if skip {
            cmd.arg("--no-verify");
        }
        cmd.args(["../receiver.git", "target"]);
        cmd.output()
    };
    assert!(!push(false)?.status.success());
    assert_eq!(
        fs::read_to_string(repo.join("push-hook"))?,
        format!(
            "../receiver.git ../receiver.git\nrefs/heads/target {id} refs/heads/target {}\n",
            "0".repeat(64)
        )
    );
    assert!(!receiver.join("refs/heads/target").exists());
    let result = push(true)?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        fs::read_to_string(receiver.join("refs/heads/target"))?.trim(),
        id
    );
    Ok(())
}

#[test]
fn applypatch_hooks_can_edit_and_reject_a_staged_patch() -> Result {
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("source");
    initialize(&source, "sha1", "files")?;
    fs::write(source.join("file"), "base\n")?;
    ok(both(&source, false).args(["add", "file"]))?;
    ok(both(&source, false).args(["commit", "-m", "base"]))?;
    let receiver = temp.path().join("receiver");
    fs::create_dir(&receiver)?;
    ok(both(&receiver, false).args(["clone", "../source", "."]))?;
    fs::write(source.join("file"), "next\n")?;
    ok(both(&source, false).args(["commit", "-am", "patch"]))?;
    let mail = ok(both(&source, false).args(["format-patch", "-1", "--stdout"]))?.stdout;
    fs::write(receiver.join("mail"), mail)?;
    let hooks = receiver.join(".git/hooks");
    script(
        &hooks.join("applypatch-msg"),
        "echo 'mail hook message' > \"$1\"",
    )?;
    script(
        &hooks.join("pre-applypatch"),
        "test \"$(cat file)\" = next && touch saw-staged; exit 1",
    )?;
    let before = ok(both(&receiver, false).args(["rev-parse", "HEAD"]))?.stdout;
    let rejected = both(&receiver, true).args(["am", "mail"]).output()?;
    assert!(!rejected.status.success());
    assert!(
        receiver.join("saw-staged").exists(),
        "{}",
        String::from_utf8_lossy(&rejected.stderr)
    );
    assert_eq!(
        ok(both(&receiver, false).args(["rev-parse", "HEAD"]))?.stdout,
        before
    );
    assert_eq!(
        ok(both(&receiver, false).args(["diff", "--cached", "--name-only"]))?.stdout,
        b"file\n"
    );
    ok(both(&receiver, true).args(["am", "--continue", "-n"]))?;
    assert_eq!(
        ok(both(&receiver, false).args(["log", "-1", "--format=%s"]))?.stdout,
        b"mail hook message\n"
    );
    assert!(!receiver.join(".git/rebase-apply").exists());
    ok(both(&receiver, false).args(["fsck", "--strict"]))?;
    Ok(())
}
