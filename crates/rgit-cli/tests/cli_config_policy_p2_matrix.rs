//! PWR-711. Independent fixtures, black-box Git oracle. Keep all program
//! selection local to each child, including when the runner sets a pager.
use crate::support::Result;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::{TempDir, tempdir};

const RGIT: &str = env!("CARGO_BIN_EXE_rgit");

fn command(bin: &str, dir: &Path) -> Command {
    let mut cmd = Command::new(bin);
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            cmd.env_remove(key);
        }
    }
    cmd.current_dir(dir)
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", dir.join("empty-global"))
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .env("TERM", "dumb")
        .env("COLUMNS", "80")
        .env("PAGER", "fallback-pager")
        .env_remove("GIT_PAGER")
        .env("EDITOR", "fallback-editor")
        .env("VISUAL", "visual-editor")
        .env_remove("GIT_EDITOR")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_AUTHOR_DATE", "@1709251199 +0545")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_DATE", "@1709251199 -0330");
    cmd
}

fn git(p: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = command("git", p).args(args).output()?;
    assert!(out.status.success(), "{args:?}: {out:?}");
    Ok(out.stdout)
}

fn repo() -> Result<TempDir> {
    let root = tempdir()?;
    git(root.path(), &["init", "-q", "-b", "trunk"])?;
    Ok(root)
}

fn compare(
    p: &Path,
    args: &[&str],
    env: &[(&str, &str)],
    input: &[u8],
    code: i32,
) -> Result<Output> {
    let run = |bin| -> Result<Output> {
        let mut child = command(bin, p)
            .args(args)
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut pipe) = child.stdin.take() {
            pipe.write_all(input)?;
        }
        Ok(child.wait_with_output()?)
    };
    let mut want = run("git")?;
    let mut got = run(RGIT)?;
    if args.contains(&"--git-path") || args.contains(&"--show-prefix") {
        for out in [&mut want, &mut got] {
            for byte in &mut out.stdout {
                if *byte == b'\\' {
                    *byte = b'/';
                }
            }
        }
    }
    assert_eq!(want.status.code(), Some(code), "oracle {args:?}: {want:?}");
    assert_eq!(
        (got.status.code(), &got.stdout),
        (Some(code), &want.stdout),
        "{args:?} {env:?}: {got:?} vs {want:?}"
    );
    if code >= 128 {
        assert!(!got.stderr.is_empty(), "{args:?}");
    }
    Ok(got)
}

fn same(p: &Path, args: &[&str]) -> Result {
    compare(p, args, &[], b"", 0)?;
    Ok(())
}

// upstream=t0006
#[test]
fn date_offsets_and_fractional_seconds() -> Result {
    let root = repo()?;
    let p = root.path();
    for date in [
        "@0 +0000",
        "2024-02-29T23:59:59+05:45",
        "2024-02-29 23:59:59 +0545",
        "2024-02-29T23:59:59.123-0330",
        "2024-02-29T23:59:59.123456Z",
        "invalid",
    ] {
        compare(
            p,
            &["var", "GIT_AUTHOR_IDENT"],
            &[("GIT_AUTHOR_DATE", date)],
            b"",
            if date == "invalid" { 128 } else { 0 },
        )?;
    }
    git(p, &["commit", "-q", "--allow-empty", "-m", "leap"])?;
    for style in [
        "raw",
        "iso-strict",
        "rfc2822",
        "unix",
        "format:%Y-%m-%d %H:%M:%S %z",
    ] {
        same(
            p,
            &["log", "-1", "--format=%ad|%cd", &format!("--date={style}")],
        )?;
    }
    Ok(())
}

// upstream=t7005
// upstream=t7006
#[test]
fn editor_and_pager_precedence() -> Result {
    let root = repo()?;
    let p = root.path();
    for (name, key, override_name) in [
        ("GIT_EDITOR", "core.editor", "git-editor"),
        ("GIT_SEQUENCE_EDITOR", "sequence.editor", "sequence-editor"),
        ("GIT_PAGER", "core.pager", "git-pager"),
    ] {
        same(p, &["var", name])?;
        let configured = format!("{key}=custom --argument");
        let args = ["-c", &configured, "var", name];
        same(p, &args)?;
        compare(p, &args, &[(name, override_name)], b"", 0)?;
    }
    compare(p, &["var", "GIT_EDITOR"], &[("TERM", "xterm")], b"", 0)?;
    compare(p, &["var", "GIT_PAGER"], &[("GIT_PAGER", "")], b"", 0)?;
    same(
        p,
        &["-c", "core.editor=from-core", "var", "GIT_SEQUENCE_EDITOR"],
    )?;
    git(
        p,
        &["commit", "-q", "--allow-empty", "-m", "no pager on a pipe"],
    )?;
    for flag in ["--paginate", "--no-pager"] {
        let out = compare(
            p,
            &[flag, "log", "-1", "--format=%s"],
            &[("GIT_PAGER", "nonexistent-fixture-program")],
            b"",
            0,
        )?;
        assert!(out.stderr.is_empty());
    }
    Ok(())
}

// upstream=t9002
#[test]
fn column_layout_and_usage() -> Result {
    let root = repo()?;
    let p = root.path();
    let input = b"aa\nb\nccc\nd\ne";
    for mode in [
        "always",
        "column",
        "row",
        "plain",
        "never",
        "auto",
        "row,dense",
        "column,dense",
    ] {
        for width in [6, 10, 14] {
            compare(
                p,
                &[
                    "column",
                    &format!("--mode={mode}"),
                    &format!("--width={width}"),
                    "--indent=>",
                    "--nl=!",
                    "--padding=1",
                ],
                &[],
                input,
                0,
            )?;
        }
    }
    for args in [
        &[
            "-c",
            "column.ui=row",
            "-c",
            "column.branch=column",
            "column",
            "--command=branch",
            "--width=9",
        ][..],
        &["column", "--mode=row", "--padding=0", "--width=10"],
        &["column", "--mode=row", "--padding=2", "--width=10"],
        &["column", "--mode=row", "--width=8"],
    ] {
        compare(p, args, &[], input, 0)?;
    }
    compare(
        p,
        &["column", "--mode=row", "--width=12"],
        &[],
        "été\nx\nλ\n".as_bytes(),
        0,
    )?;
    for text in [
        "a\n東京\nע\nx\n",
        "a\ne\u{301}\nb\nx\n",
        "\x1b[31mred\x1b[m\nb\nccc\nd\ne\n",
    ] {
        compare(
            p,
            &["column", "--mode=row", "--width=8"],
            &[],
            text.as_bytes(),
            0,
        )?;
    }
    compare(p, &["column", "--mode=row"], &[("COLUMNS", "9")], input, 0)?;
    compare(p, &["column", "--mode=column"], &[], b"", 0)?;
    for args in [
        ["column", "--mode=unknown"],
        ["column", "--unknown"],
        ["column", "--width"],
    ] {
        compare(p, &args, &[], b"", 129)?;
    }
    Ok(())
}

// upstream=t1303
// upstream=t1306
// upstream=t1309
#[test]
fn config_layers_and_early_selection() -> Result {
    let root = repo()?;
    let p = root.path();
    fs::create_dir_all(p.join("xdg/git"))?;
    fs::write(
        p.join("xdg/git/config"),
        "[demo]\n value = xdg\n[alias]\n read-layer = config --get demo.value\n",
    )?;
    fs::write(
        p.join(".gitconfig"),
        "[demo]\n value = home\n[include]\n path = extra\n",
    )?;
    fs::write(p.join("extra"), "[demo]\n value = \"  quoted # ; \"\n")?;
    git(p, &["config", "demo.value", "local"])?;
    for args in [
        &["config", "--show-scope", "--get-all", "demo.value"][..],
        &["-c", "demo.value=override", "read-layer"],
        &[
            "config",
            "--global",
            "--includes",
            "--get-all",
            "demo.value",
        ],
    ] {
        let run = |bin| {
            command(bin, p)
                .env_remove("GIT_CONFIG_GLOBAL")
                .args(args)
                .output()
        };
        let want = run("git")?;
        let got = run(RGIT)?;
        assert!(
            want.status.success() && got.status.success(),
            "{args:?}: {got:?} {want:?}"
        );
        assert_eq!(got.stdout, want.stdout, "{args:?}");
    }
    let env = [
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "demo.value"),
        ("GIT_CONFIG_VALUE_0", "env"),
        ("DEMO_VALUE", "command"),
    ];
    compare(
        p,
        &[
            "--config-env=demo.value=DEMO_VALUE",
            "config",
            "--get-all",
            "demo.value",
        ],
        &env,
        b"",
        0,
    )?;
    compare(
        p,
        &[
            "--config-env",
            "demo.value=DEMO_VALUE",
            "config",
            "--get",
            "demo.value",
        ],
        &env,
        b"",
        0,
    )?;
    compare(
        p,
        &[
            "--config-env=demo.value=GIT_MISSING_FIXTURE_VALUE",
            "config",
            "--get",
            "demo.value",
        ],
        &env,
        b"",
        128,
    )?;
    fs::write(
        p.join(".gitmodules"),
        "[submodule \"nested.Name\"]\n path = lib/sub\n url = ../upstream.git\n branch = .\n",
    )?;
    same(
        p,
        &[
            "config",
            "--file=.gitmodules",
            "--get-regexp",
            "^submodule\\.nested\\.Name\\.",
        ],
    )?;
    fs::write(
        p.join("odd"),
        b"[section \"X\"]\r\n flag\r\n empty =\r\n text = a\\\nb\\tend # tail\n",
    )?;
    same(p, &["config", "--file=odd", "-z", "--list"])?;
    Ok(())
}

#[test]
fn url_specificity_and_malformed_targets() -> Result {
    let root = repo()?;
    let p = root.path();
    fs::write(
        p.join("urls"),
        r#"[http]
    policy = fallback
[http "https://*.example.org"]
    policy = wildcard
[http "https://site.example.org/team"]
    policy = team
[http "https://dev@site.example.org/team"]
    policy = dev
[http "https://site.example.org/team/repo"]
    policy = repo
"#,
    )?;
    for url in [
        "https://site.example.org/teamwork",
        "https://site.example.org/team",
        "https://DEV@site.example.org/team",
        "https://dev@SITE.example.org:00443/%74eam/./x",
        "https://dev@site.example.org/team/other/../repo/file",
        "https://site.example.org:444/team",
        "https://other.site.example.org/team",
        "file:///work",
    ] {
        same(
            p,
            &[
                "config",
                "--file=urls",
                "--get-urlmatch",
                "http.policy",
                url,
            ],
        )?;
    }
    for url in [
        "https:///team",
        "https://site.example.org:0",
        "https://site.example.org:65536",
        "https://site.example.org/%xx",
        "https://site.example.org/%",
        "https://site.example.org/../team",
    ] {
        compare(
            p,
            &[
                "config",
                "--file=urls",
                "--get-urlmatch",
                "http.policy",
                url,
            ],
            &[],
            b"",
            128,
        )?;
    }
    Ok(())
}

// upstream=t1350
// upstream=t3413
// upstream=t5401
// upstream=t5403
// upstream=t5571
// upstream=t7505
#[test]
fn hook_paths_and_explicit_dispatch_boundary() -> Result {
    let root = repo()?;
    let p = root.path();
    fs::create_dir(p.join("local hooks"))?;
    git(p, &["config", "core.hooksPath", "local hooks"])?;
    for event in [
        "pre-rebase",
        "update",
        "post-update",
        "post-checkout",
        "pre-push",
        "prepare-commit-msg",
    ] {
        let path = format!("hooks/{event}");
        same(p, &["rev-parse", "--git-path", &path])?;
        same(
            p,
            &[
                "-c",
                "core.hooksPath=alternate",
                "rev-parse",
                "--git-path",
                &path,
            ],
        )?;
        // Direct dispatch is outside the CLI's command-specific launchers.
        // No external git-hook program should be visible to this test.
        let out = command(RGIT, p)
            .env("PATH", p)
            .args(["hook", "run", event])
            .output()?;
        assert_eq!(out.status.code(), Some(128), "{event}: {out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("unknown Git command 'hook'"),
            "{out:?}"
        );
    }
    Ok(())
}

// Invalid hook configuration must not silently bypass the command's
// preflight. This exercise needs no executable files on either platform.
#[test]
fn invalid_hook_path_blocks_checkout_commit_and_push() -> Result {
    let root = repo()?;
    let p = root.path();
    git(p, &["commit", "--allow-empty", "-qm", "base"])?;
    git(p, &["branch", "topic"])?;
    git(p, &["init", "-q", "--bare", "receiver"])?;
    let head = git(p, &["rev-parse", "HEAD"])?;
    for args in [
        &["-c", "core.hooksPath", "checkout", "topic"][..],
        &[
            "-c",
            "core.hooksPath",
            "commit",
            "--allow-empty",
            "-m",
            "blocked",
        ],
        &[
            "-c",
            "core.hooksPath",
            "push",
            "receiver",
            "HEAD:refs/heads/topic",
        ],
    ] {
        let out = compare(p, args, &[], b"", 128)?;
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .to_ascii_lowercase()
                .contains("hookspath"),
            "{out:?}"
        );
        assert_eq!(git(p, &["rev-parse", "HEAD"])?, head);
        assert_eq!(git(p, &["symbolic-ref", "HEAD"])?, b"refs/heads/trunk\n");
        assert!(git(&p.join("receiver"), &["for-each-ref"])?.is_empty());
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn pre_rebase_refusal_precedes_publication() -> Result {
    use std::os::unix::fs::PermissionsExt;
    let root = repo()?;
    let p = root.path();
    git(p, &["commit", "-q", "--allow-empty", "-m", "base"])?;
    git(p, &["branch", "topic"])?;
    git(p, &["commit", "-q", "--allow-empty", "-m", "advance"])?;
    git(p, &["checkout", "-q", "topic"])?;
    let old = git(p, &["rev-parse", "HEAD"])?;
    fs::create_dir(p.join("handlers"))?;
    let path = p.join("handlers/pre-rebase");
    fs::write(&path, b"#!/bin/sh\necho called > marker\nexit 1\n")?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    let args = ["-c", "core.hooksPath=handlers", "rebase", "trunk"];
    let oracle = command("git", p).args(args).output()?;
    assert!(
        !oracle.status.success() && p.join("marker").is_file(),
        "{oracle:?}"
    );
    fs::remove_file(p.join("marker"))?;
    let out = command(RGIT, p).args(args).output()?;
    assert_eq!(out.status.code(), Some(128), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("pre-rebase"));
    assert!(!p.join("marker").exists());
    assert_eq!(git(p, &["rev-parse", "HEAD"])?, old);
    assert!(!p.join(".git/rebase-merge").exists());
    let bypass = command(RGIT, p)
        .args([
            "-c",
            "core.hooksPath=handlers",
            "rebase",
            "--no-verify",
            "trunk",
        ])
        .output()?;
    assert!(bypass.status.success(), "{bypass:?}");
    assert_eq!(
        git(p, &["rev-parse", "HEAD"])?,
        git(p, &["rev-parse", "trunk"])?
    );
    assert!(!p.join("marker").exists());
    Ok(())
}

#[test]
fn local_push_refuses_receiver_hooks() -> Result {
    let root = repo()?;
    let p = root.path();
    git(p, &["commit", "-q", "--allow-empty", "-m", "initial"])?;
    git(p, &["init", "--bare", "-q", "receiver"])?;
    let dest = p.join("receiver");
    for name in ["update", "post-update", "post-receive"] {
        let hook = dest.join("hooks").join(name);
        fs::create_dir_all(dest.join("hooks"))?;
        fs::write(&hook, b"fixture")?;
        let out = command(RGIT, p)
            .args(["push", "receiver", "HEAD:refs/heads/topic"])
            .output()?;
        assert!(
            !out.status.success()
                && String::from_utf8_lossy(&out.stderr)
                    .to_ascii_lowercase()
                    .contains("hook"),
            "{out:?}"
        );
        assert!(git(&dest, &["for-each-ref"])?.is_empty());
        fs::remove_file(hook)?;
    }
    Ok(())
}

// upstream=t0092
// upstream=t0211
#[test]
fn diagnostic_modes_and_trace_performance_events() -> Result {
    let root = repo()?;
    let p = root.path();
    for (bin, dir) in [("git", "reference"), (RGIT, "native")] {
        let output = command(bin, p)
            .env("GIT_EDITOR", ":")
            .args(["bugreport", "-s", "matrix", "--diagnose=stats", "-o", dir])
            .output()?;
        assert!(output.status.success(), "{output:?}");
        let text = fs::read_to_string(p.join(dir).join("git-bugreport-matrix.txt"))?;
        for heading in ["[System Info]", "[Enabled Hooks]"] {
            assert!(text.contains(heading), "{text}");
        }
        let archive = fs::read(p.join(dir).join("git-diagnostics-matrix.zip"))?;
        assert!(archive.starts_with(b"PK\x03\x04"));
        assert!(archive.windows(15).any(|w| w == b"diagnostics.log"));
        assert!(!archive.windows(11).any(|w| w == b".git/config"));
        for (key, code) in [("core.bare", 0), ("demo.absent", 1)] {
            let out = command(bin, p)
                .env("GIT_TRACE2_PERF", "1")
                .env("GIT_TRACE2_PERF_BRIEF", "1")
                .args(["-c", "demo.value=private-value", "config", "--get", key])
                .output()?;
            assert_eq!(out.status.code(), Some(code));
            let trace = String::from_utf8(out.stderr)?;
            let mut events = trace.lines();
            for name in ["version", "start", "cmd_name", "exit", "atexit"] {
                let line = events
                    .find(|line| line.split('|').any(|field| field.trim() == name))
                    .ok_or_else(|| format!("missing {name} in {trace}"))?;
                if name.ends_with("exit") {
                    assert!(line.contains(&format!("code:{code}")));
                }
                if name == "cmd_name" {
                    assert!(line.contains("config"));
                }
            }
            if bin == RGIT {
                assert!(!trace.contains("private-value"));
            }
        }
    }
    fs::write(p.join("empty-global"), "[trace2]\n perfTarget = 1\n")?;
    for bin in ["git", RGIT] {
        let configured = command(bin, p).args(["rev-parse", "--git-dir"]).output()?;
        assert!(
            configured.status.success()
                && String::from_utf8_lossy(&configured.stderr).contains("cmd_name"),
            "{configured:?}"
        );
        let out = command(bin, p)
            .env("GIT_TRACE2_PERF", "0")
            .args(["rev-parse", "--git-dir"])
            .output()?;
        assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    }
    Ok(())
}

// upstream=t0200
// upstream=t0201
// upstream=t3910
#[test]
fn c_locale_and_utf8_round_trips() -> Result {
    let root = repo()?;
    let p = root.path();
    let path = "café-東京.txt";
    fs::write(p.join(path), "combining e\u{301} and π\n")?;
    git(p, &["add", "--", path])?;
    git(p, &["commit", "-q", "-m", "Résumé — 東京"])?;
    for locale in ["C", "POSIX"] {
        for args in [
            &["log", "-1", "--format=%ad %s", "--date=format:%A %B %Y"][..],
            &["ls-files"],
            &["-c", "core.quotePath=false", "ls-files"],
            &["ls-files", "-z"],
            &["log", "--encoding=none", "-1", "--format=%B"],
            &["log", "--encoding=UTF-8", "-1", "--format=%an %s"],
        ] {
            compare(p, args, &[("LC_ALL", locale), ("LANGUAGE", "fr")], b"", 0)?;
        }
    }
    fs::write(p.join("latin"), b"caf\xe9\n")?;
    git(
        p,
        &[
            "-c",
            "i18n.commitEncoding=ISO-8859-1",
            "commit",
            "--allow-empty",
            "-q",
            "-F",
            "latin",
        ],
    )?;
    for encoding in ["UTF-8", "none", "ISO-8859-1"] {
        same(
            p,
            &[
                "log",
                "-1",
                &format!("--encoding={encoding}"),
                "--format=%e|%s",
            ],
        )?;
    }
    Ok(())
}

// upstream=t0034
// upstream=t5900
#[test]
fn repository_selection_and_usage() -> Result {
    let root = repo()?;
    let p = root.path();
    git(p, &["init", "-q", "-b", "other", "nested"])?;
    fs::create_dir(p.join("nested/sub"))?;
    same(
        p,
        &[
            "-C",
            "nested",
            "-C",
            "sub",
            "symbolic-ref",
            "--short",
            "HEAD",
        ],
    )?;
    let env = [("GIT_DIR", "../../.git"), ("GIT_WORK_TREE", "../..")];
    compare(
        p,
        &["-C", "nested/sub", "rev-parse", "--show-prefix"],
        &env,
        b"",
        0,
    )?;
    compare(
        p,
        &[
            "-C",
            "nested/sub",
            "--git-dir=../.git",
            "--work-tree=..",
            "symbolic-ref",
            "HEAD",
        ],
        &env,
        b"",
        0,
    )?;
    git(p, &["config", "safe.directory", "*"])?;
    let simulated = [("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1")];
    compare(p, &["rev-parse", "--git-dir"], &simulated, b"", 128)?;
    compare(
        p,
        &["-c", "safe.directory=*", "rev-parse", "--git-dir"],
        &simulated,
        b"",
        0,
    )?;
    for flag in ["-C", "-c", "--git-dir", "--work-tree", "--config-env"] {
        compare(p, &[flag], &[], b"", 129)?;
    }
    Ok(())
}

// upstream=t1302
// upstream=t1901
#[test]
fn format_modes_and_version_gates() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let root = tempdir()?;
            let p = root.path();
            git(
                p,
                &[
                    "init",
                    "-q",
                    &format!("--object-format={hash}"),
                    &format!("--ref-format={refs}"),
                ],
            )?;
            same(
                p,
                &[
                    "rev-parse",
                    "--show-object-format=input",
                    "--show-object-format=storage",
                    "--show-object-format=output",
                    "--show-ref-format",
                ],
            )?;
            // Older Git installations have no repo info command.
            let info = [
                "repo",
                "info",
                "-z",
                "references.format",
                "layout.bare",
                "object.format",
            ];
            let native = command(RGIT, p).args(info).output()?;
            assert!(native.status.success(), "{native:?}");
            assert_eq!(
                native.stdout,
                format!("references.format\n{refs}\0layout.bare\nfalse\0object.format\n{hash}\0")
                    .as_bytes()
            );
            if command("git", p)
                .args(["repo", "info", "--keys"])
                .output()?
                .status
                .success()
            {
                assert_eq!(git(p, &info)?, native.stdout);
            }
            compare(
                p,
                &["rev-parse", "--show-object-format=bogus"],
                &[],
                b"",
                128,
            )?;
            let out = compare(p, &["hash-object", "--stdin"], &[], b"format\0probe", 0)?;
            assert_eq!(out.stdout.len(), if hash == "sha1" { 41 } else { 65 });
            let path = p.join(".git/config");
            let base = fs::read_to_string(&path)?;
            for (version, extension, code) in [
                (1, "noop = true", 0),
                (1, "future = yes", 128),
                (2, "noop = true", 128),
            ] {
                fs::write(
                    &path,
                    format!(
                        "{base}\n[core]\nrepositoryFormatVersion = {version}\n[extensions]\n{extension}\n"
                    ),
                )?;
                compare(p, &["rev-parse", "--show-object-format"], &[], b"", code)?;
            }
        }
    }
    Ok(())
}
