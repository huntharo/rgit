//! PWR-698. All repositories and inputs are generated here. Git is an
//! independent process oracle, never an implementation dependency.
use crate::support::Result;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::{TempDir, tempdir};

const NATIVE: &str = env!("CARGO_BIN_EXE_rgit");

fn command(program: &str, dir: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(dir);
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            cmd.env_remove(key);
        }
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", dir.join("empty-global"))
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .env("GIT_AUTHOR_NAME", "Example")
        .env("GIT_AUTHOR_EMAIL", "example@example.invalid")
        .env("GIT_COMMITTER_NAME", "Example")
        .env("GIT_COMMITTER_EMAIL", "example@example.invalid")
        .env("GIT_AUTHOR_DATE", "@1700000000 +0130")
        .env("GIT_COMMITTER_DATE", "@1700000000 -0300")
        .env("LC_ALL", "C")
        .env("GIT_EDITOR", ":")
        .env("TERM", "dumb");
    cmd
}

fn ok(cmd: &mut Command) -> Result<Output> {
    let o = cmd.output()?;
    assert!(o.status.success(), "{cmd:?}: {o:?}");
    Ok(o)
}

fn git(dir: &Path, args: &[&str]) -> Result<Output> {
    ok(command("git", dir).args(args))
}

fn fixture() -> Result<TempDir> {
    let root = tempdir()?;
    git(root.path(), &["init", "-q", "-b", "trunk"])?;
    Ok(root)
}

fn compare(dir: &Path, args: &[&str], env: &[(&str, &str)], input: &[u8]) -> Result<Output> {
    let run = |program| -> Result<Output> {
        let mut child = command(program, dir)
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
    let want = run("git")?;
    let got = run(NATIVE)?;
    assert_eq!(
        (got.status.code(), &got.stdout),
        (want.status.code(), &want.stdout),
        "{args:?} {env:?}: {got:?} vs {want:?}"
    );
    Ok(got)
}
fn same(dir: &Path, args: &[&str]) -> Result {
    let output = compare(dir, args, &[], b"")?;
    assert!(output.status.success(), "{args:?}: {output:?}");
    Ok(())
}

// upstream=t0000
// upstream=t0013
// Non-colliding binary controls around the SHA-1 block boundary. The
// catalog does not supply a collision pair.
#[test]
fn hash_and_index_roundtrip() -> Result {
    for hash in ["sha1", "sha256"] {
        let root = tempdir()?;
        let p = root.path();
        git(p, &["init", "-q", &format!("--object-format={hash}")])?;
        for len in [0, 55, 56, 63, 64, 65, 127, 128] {
            let input = vec![0x81; len];
            let o = compare(p, &["hash-object", "--stdin"], &[], &input)?;
            assert_eq!(o.stdout.len(), if hash == "sha1" { 41 } else { 65 });
        }
        fs::write(p.join("sample.bin"), [0, 1, 0, 255])?;
        git(p, &["add", "sample.bin"])?;
        same(p, &["ls-files", "--stage"])?;
        same(p, &["write-tree"])?;
    }
    Ok(())
}

// upstream=t0007
#[test]
fn logical_variables_and_init_defaults() -> Result {
    let root = tempdir()?;
    let p = root.path();
    for key in [
        "GIT_AUTHOR_IDENT",
        "GIT_COMMITTER_IDENT",
        "GIT_EDITOR",
        "GIT_SEQUENCE_EDITOR",
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
        "GIT_ATTR_SYSTEM",
        "GIT_UNKNOWN",
    ] {
        let o = compare(p, &["var", key], &[("GIT_ATTR_NOSYSTEM", "1")], b"")?;
        if key == "GIT_UNKNOWN" {
            assert_eq!(o.status.code(), Some(129));
        }
    }
    same(
        p,
        &[
            "-c",
            "init.defaultBranch=topic",
            "var",
            "GIT_DEFAULT_BRANCH",
        ],
    )?;
    for (program, target) in [("git", "reference"), (NATIVE, "actual")] {
        ok(command(program, p).env("GIT_DEFAULT_HASH", "sha256").args([
            "-c",
            "init.defaultBranch=topic",
            "init",
            "-q",
            target,
        ]))?;
        let dir = p.join(target);
        assert_eq!(
            git(&dir, &["symbolic-ref", "--short", "HEAD"])?.stdout,
            b"topic\n"
        );
        assert_eq!(
            git(&dir, &["rev-parse", "--show-object-format"])?.stdout,
            b"sha256\n"
        );
    }
    Ok(())
}

// upstream=t0012
#[test]
fn help_and_usage_status() -> Result {
    let root = fixture()?;
    for args in [
        &["help", "-a", "add"][..],
        &["help", "-g", "add"],
        &["help", "-a", "-g"],
        &["--unknown-pwr-option"],
    ] {
        let o = compare(root.path(), args, &[], b"")?;
        assert_eq!(o.status.code(), Some(129));
        assert!(!o.stderr.is_empty());
    }
    for args in [
        &["help", "-a"][..],
        &["help", "-c"],
        &["help", "--config-sections-for-completion"],
        &["help", "-g"],
        &["version", "--build-options"],
        &["status", "-h"],
        &["--version"],
        &["version"],
    ] {
        for program in ["git", NATIVE] {
            assert!(
                !ok(command(program, root.path()).args(args))?
                    .stdout
                    .is_empty()
            );
        }
    }
    Ok(())
}

// upstream=t0030
#[test]
fn comment_prefix_and_cleanup() -> Result {
    let root = fixture()?;
    for args in [
        &["stripspace"][..],
        &["stripspace", "-s"],
        &["stripspace", "-c"],
        &["-c", "core.commentChar=;", "stripspace", "-s"],
        &["-c", "core.commentChar=", "stripspace", "-s"],
    ] {
        compare(
            root.path(),
            args,
            &[],
            b"\n;hide\n#hide\n\titem \r\n\n\nend ",
        )?;
    }
    Ok(())
}

// upstream=t0068
#[test]
fn configured_repositories_preserve_order_and_keep_going() -> Result {
    let root = tempdir()?;
    let p = root.path();
    for name in ["first", "last"] {
        git(p, &["init", "-q", "-b", name, name])?;
    }
    for keep in [true, false] {
        let mut args = vec![
            "-c",
            "group.repo=first",
            "-c",
            "group.repo=missing",
            "-c",
            "group.repo=last",
            "for-each-repo",
            "--config=group.repo",
        ];
        if keep {
            args.push("--keep-going");
        }
        args.extend(["--", "symbolic-ref", "--short", "HEAD"]);
        let o = compare(p, &args, &[], b"")?;
        assert_eq!(
            o.stdout,
            if keep {
                b"first\nlast\n".as_slice()
            } else {
                b"first\n"
            }
        );
    }
    Ok(())
}

// upstream=t9003
#[test]
fn autocorrect_modes() -> Result {
    let root = fixture()?;
    for mode in ["false", "off", "0", "never", "immediate", "-1", "true"] {
        let o = compare(
            root.path(),
            &[
                "-c",
                &format!("help.autocorrect={mode}"),
                "sttus",
                "--short",
            ],
            &[],
            b"",
        )?;
        assert_eq!(
            o.status.success(),
            matches!(mode, "immediate" | "-1" | "true")
        );
        assert_eq!(
            String::from_utf8_lossy(&o.stderr).contains("status"),
            mode != "never"
        );
    }
    Ok(())
}

// upstream=t0014
#[test]
fn alias_expansion_and_cycles() -> Result {
    let root = fixture()?;
    let p = root.path();
    same(
        p,
        &[
            "-c",
            "alias.one=two",
            "-c",
            "alias.two=var",
            "one",
            "GIT_EDITOR",
        ],
    )?;
    let o = compare(
        p,
        &["-c", "alias.one=two", "-c", "alias.two=one", "one"],
        &[],
        b"",
    )?;
    assert_eq!(o.status.code(), Some(128));
    let aliases = [
        "-c",
        "alias.Legacy=var",
        "-c",
        "alias.Mixed.command=var",
        "-c",
        "alias.invalid.key=value",
    ];
    let mut list = aliases.to_vec();
    list.push("--list-cmds=alias");
    let output = ok(command(NATIVE, p).args(&list))?;
    assert_eq!(output.stdout, b"legacy\nMixed\n");
    if git(p, &list)?.stdout == output.stdout {
        let mut args = aliases.to_vec();
        args.extend(["Mixed", "GIT_EDITOR"]);
        same(p, &args)?;
    } else {
        eprintln!("Git lacks case-sensitive alias subsections");
        assert_eq!(
            ok(command(NATIVE, p)
                .args(aliases)
                .args(["Mixed", "GIT_EDITOR"]))?
            .stdout,
            b":\n"
        );
    }
    Ok(())
}

// upstream=t1301
#[test]
fn shared_init_modes_and_preflight() -> Result {
    let root = tempdir()?;
    let p = root.path();
    for mode in ["0400", "group", "all", "0600", "0660"] {
        for (program, target) in [("git", "oracle"), (NATIVE, "native")] {
            let dir = format!("{target}-{mode}");
            let o = command(program, p)
                .args(["init", "-q", &format!("--shared={mode}"), &dir])
                .output()?;
            if mode == "0400" {
                assert_eq!(o.status.code(), Some(128));
                assert!(!p.join(dir).exists());
                continue;
            }
            assert!(o.status.success(), "{o:?}");
            for key in ["core.sharedrepository", "receive.denynonfastforwards"] {
                assert_eq!(
                    git(&p.join(&dir), &["config", key])?.stdout,
                    git(&p.join(format!("oracle-{mode}")), &["config", key])?.stdout
                );
            }
            fs::write(p.join(&dir).join("shared"), b"contents")?;
            ok(command(program, &p.join(&dir)).args(["add", "shared"]))?;
            let id = String::from_utf8(git(&p.join(&dir), &["rev-parse", ":shared"])?.stdout)?;
            let fan = format!(".git/objects/{}", &id[..2]);
            let object = format!("{fan}/{}", id[2..].trim());
            assert!(p.join(&dir).join(&object).is_file());
            #[cfg(unix)]
            for leaf in [
                ".git",
                ".git/index",
                &fan,
                &object,
                ".git/config",
                ".git/HEAD",
                ".git/objects",
                ".git/refs",
            ] {
                use std::os::unix::fs::PermissionsExt;
                let bits = |dir: &str| -> Result<u32> {
                    Ok(fs::metadata(p.join(dir).join(leaf))?.permissions().mode() & 0o2777)
                };
                assert_eq!(
                    bits(&dir)?,
                    bits(&format!("oracle-{mode}"))?,
                    "{mode} {leaf}"
                );
            }
        }
    }
    Ok(())
}

// upstream=t1304
#[test]
fn default_acl_object_creation() -> Result {
    let root = fixture()?;
    let p = root.path();
    #[cfg(target_os = "linux")]
    let acl = Command::new("setfacl")
        .args(["-m", "d:g::r-x"])
        .arg(p.join(".git/objects"))
        .status()
        .is_ok_and(|s| s.success());
    #[cfg(not(target_os = "linux"))]
    let acl = false;
    if !acl {
        eprintln!("POSIX default ACL unavailable, checking ordinary object publication");
    }
    fs::write(p.join("data"), b"acl fixture")?;
    ok(command(NATIVE, p).args(["add", "data"]))?;
    let id = String::from_utf8(git(p, &["rev-parse", ":data"])?.stdout)?;
    assert_eq!(
        git(p, &["cat-file", "blob", id.trim()])?.stdout,
        b"acl fixture"
    );
    #[cfg(target_os = "linux")]
    if acl {
        let file = p.join(".git/objects").join(&id[..2]).join(id[2..].trim());
        let o = ok(Command::new("getfacl").arg("-c").arg(file))?;
        assert!(String::from_utf8_lossy(&o.stdout).contains("group::r"));
    }
    Ok(())
}

// upstream=t1307
#[test]
fn blob_config_bom_and_refusals() -> Result {
    let root = fixture()?;
    let p = root.path();
    fs::write(p.join("values"), b"[feature]\nactive = yes\n")?;
    fs::write(p.join("marked"), b"\xef\xbb\xbf[feature]\nactive = yes\n")?;
    same(p, &["config", "-f", "marked", "--bool", "feature.active"])?;
    git(p, &["add", "values", "marked"])?;
    git(p, &["commit", "-qm", "settings"])?;
    same(
        p,
        &["config", "--blob=HEAD:values", "--bool", "feature.active"],
    )?;
    for args in [
        &["config", "--blob=HEAD:missing", "--list"][..],
        &["config", "--blob=HEAD:marked", "feature.active"],
        &["config", "--blob=HEAD", "--list"],
        &["config", "--blob=HEAD:values", "--system", "--list"],
        &["config", "--blob=HEAD:values", "feature.active", "no"],
        &["config", "--blob=HEAD:values", "--unset", "feature.active"],
    ] {
        assert!(!compare(p, args, &[], b"")?.status.success());
    }
    Ok(())
}

// upstream=t1310
#[test]
fn typed_defaults_and_stack_precedence() -> Result {
    let root = fixture()?;
    let p = root.path();
    same(
        p,
        &[
            "config",
            "-f",
            "absent",
            "--bool",
            "--default=yes",
            "example.key",
        ],
    )?;
    same(
        p,
        &[
            "-c",
            "example.key=no",
            "config",
            "--bool",
            "--default=yes",
            "example.key",
        ],
    )?;
    for args in [
        &["config", "--type=int", "--default=wrong", "example.key"][..],
        &["config", "--default=yes", "--unset", "example.key"],
    ] {
        assert!(!compare(p, args, &[], b"")?.status.success());
    }
    same(
        p,
        &[
            "config",
            "--show-scope",
            "--show-origin",
            "--null",
            "--default=yes",
            "--bool",
            "--get",
            "demo.missing",
        ],
    )?;
    fs::write(p.join("included"), "[example]\n key = included\n")?;
    fs::write(
        p.join("empty-global"),
        "[include]\n path = included\n[example]\n key = global\n",
    )?;
    git(p, &["config", "extensions.worktreeConfig", "true"])?;
    git(p, &["config", "example.key", "local"])?;
    git(p, &["config", "--worktree", "example.key", "tree"])?;
    let o = compare(
        p,
        &[
            "--config-env=example.key=PWR_VALUE",
            "-c",
            "example.key=last",
            "config",
            "--show-scope",
            "--get-all",
            "example.key",
        ],
        &[
            ("PWR_VALUE", "environment"),
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "example.key"),
            ("GIT_CONFIG_VALUE_0", "count"),
        ],
        b"",
    )?;
    assert!(o.stdout.ends_with(b"command\tlast\n"));
    same(
        p,
        &[
            "-c",
            "http.sslVerify=false",
            "-c",
            "http.https://example.invalid/path/.sslVerify=true",
            "config",
            "--get-urlmatch",
            "http.sslVerify",
            "https://example.invalid/path/file",
        ],
    )?;
    Ok(())
}

// upstream=t1311
#[test]
fn optional_paths_are_filtered_before_last_value_and_scope() -> Result {
    let root = fixture()?;
    let p = root.path();
    fs::write(p.join("present"), "value")?;
    ok(command(NATIVE, p).args([
        "config",
        "set",
        "--append",
        "demo.path",
        ":(optional)present",
    ]))?;
    ok(command(NATIVE, p).args(["config", "--add", "demo.path", ":(optional)missing"]))?;
    same(p, &["config", "--get-all", "demo.path"])?;
    let args = ["config", "get", "--show-scope", "--path", "demo.path"];
    let o = ok(command(NATIVE, p).args(args))?;
    assert_eq!(o.stdout, b"local\tpresent\n");
    let oracle = command("git", p).args(args).output()?;
    if oracle.stdout == o.stdout {
        same(p, &["config", "--path", "--get", "demo.path"])?;
    } else {
        eprintln!("Git lacks optional path queries, using explicit contract");
    }
    fs::remove_file(p.join("present"))?;
    let o = command(NATIVE, p).args(args).output()?;
    assert_eq!(o.status.code(), Some(1));
    assert!(o.stdout.is_empty());
    Ok(())
}

// upstream=t0009
#[test]
fn invalid_heads_and_gitfiles_are_refused() -> Result {
    let root = fixture()?;
    let p = root.path();
    let head = p.join(".git/HEAD");
    for bytes in [b"".as_slice(), b"ref: invalid\n", b"not an oid\n"] {
        fs::write(&head, bytes)?;
        assert_eq!(
            compare(p, &["rev-parse", "--git-dir"], &[], b"")?
                .status
                .code(),
            Some(128)
        );
    }
    fs::write(head, "ref: refs/heads/trunk\n")?;
    fs::rename(p.join(".git"), p.join("metadata"))?;
    fs::write(p.join(".git"), "gitdir: metadata\n")?;
    same(p, &["rev-parse", "--absolute-git-dir", "--show-toplevel"])?;
    fs::write(p.join(".git"), "gitdir: absent\n")?;
    assert_eq!(
        compare(p, &["rev-parse", "--git-dir"], &[], b"")?
            .status
            .code(),
        Some(128)
    );
    Ok(())
}

// upstream=t0056
// upstream=t2300
#[test]
fn repeated_directory_changes_and_top_level() -> Result {
    let root = fixture()?;
    let p = root.path();
    fs::create_dir_all(p.join("outer/inner"))?;
    same(
        p,
        &[
            "-C",
            "outer",
            "-C",
            "",
            "-C",
            "inner",
            "rev-parse",
            "--show-prefix",
            "--show-cdup",
            "--show-toplevel",
        ],
    )?;
    same(
        p,
        &[
            "--git-dir=../.git",
            "-C",
            "outer",
            "--work-tree",
            "..",
            "rev-parse",
            "--absolute-git-dir",
            "--show-prefix",
        ],
    )?;
    same(
        p,
        &[
            "-C",
            "outer",
            "--git-dir",
            "../.git",
            "rev-parse",
            "--git-dir",
            "--show-toplevel",
        ],
    )?;
    let o = compare(
        p,
        &["-C", "missing", "-C", "..", "rev-parse", "--show-prefix"],
        &[],
        b"",
    )?;
    assert_eq!(o.status.code(), Some(128));
    Ok(())
}

// upstream=t1501
#[test]
fn explicit_and_configured_worktree_layout() -> Result {
    let root = fixture()?;
    let p = root.path();
    fs::create_dir(p.join("nested"))?;
    let args = [
        "rev-parse",
        "--is-bare-repository",
        "--is-inside-work-tree",
        "--is-inside-git-dir",
        "--show-prefix",
        "--show-toplevel",
    ];
    for tree in ["..", "."] {
        assert!(
            compare(
                &p.join("nested"),
                &args,
                &[("GIT_DIR", "../.git"), ("GIT_WORK_TREE", tree)],
                b""
            )?
            .status
            .success()
        );
    }
    git(p, &["config", "core.worktree", "../nested"])?;
    same(&p.join("nested"), &args)?;
    assert!(
        compare(p, &args, &[("GIT_WORK_TREE", ".")], b"")?
            .status
            .success()
    );
    fs::remove_file(p.join(".git/config"))?;
    fs::write(p.join(".git/config"), "[core]\n bare = true\n")?;
    same(
        p,
        &["rev-parse", "--is-bare-repository", "--is-inside-work-tree"],
    )?;
    Ok(())
}

// upstream=t1504
#[test]
fn ceilings_stop_discovery_and_ownership_together() -> Result {
    let root = fixture()?;
    let p = dunce::canonicalize(root.path())?;
    let nested = p.join("inside");
    fs::create_dir(&nested)?;
    for (ceiling, status) in [(&p, 128), (&nested, 0)] {
        let value = ceiling.to_string_lossy().replace('\\', "/");
        let o = compare(
            &nested,
            &["rev-parse", "--show-prefix"],
            &[
                ("GIT_CEILING_DIRECTORIES", &value),
                ("GIT_DISCOVERY_ACROSS_FILESYSTEM", "true"),
            ],
            b"",
        )?;
        assert_eq!(o.status.code(), Some(status));
    }
    let simulated = [("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1")];
    let args = ["rev-parse", "--show-prefix"];
    let exact = ["-c", "safe.directory=.", "rev-parse", "--git-dir"];
    assert!(compare(&p, &exact, &simulated, b"")?.status.success());
    assert_eq!(
        compare(&nested, &exact, &simulated, b"")?.status.code(),
        Some(128)
    );
    assert_eq!(
        compare(
            &nested,
            &["config", "--global", "--get", "missing.key"],
            &simulated,
            b""
        )?
        .status
        .code(),
        Some(1)
    );
    assert_eq!(
        compare(&nested, &args, &simulated, b"")?.status.code(),
        Some(128)
    );
    assert!(
        compare(
            &nested,
            &["-c", "safe.directory=*", "rev-parse", "--show-prefix"],
            &simulated,
            b""
        )?
        .status
        .success()
    );
    assert_eq!(
        compare(
            &nested,
            &[
                "-c",
                "safe.directory=*",
                "-c",
                "safe.directory=",
                "rev-parse",
                "--show-prefix"
            ],
            &simulated,
            b""
        )?
        .status
        .code(),
        Some(128)
    );
    Ok(())
}

// upstream=t1517
#[test]
fn outside_repository_hash_and_ref_checks() -> Result {
    let root = tempdir()?;
    let p = root.path();
    assert_eq!(
        compare(p, &["rev-parse", "--git-dir"], &[], b"")?
            .status
            .code(),
        Some(128)
    );
    same(p, &["check-ref-format", "--branch", "topic"])?;
    for hash in ["sha1", "sha256"] {
        let o = compare(
            p,
            &["hash-object", "--stdin"],
            &[("GIT_DEFAULT_HASH", hash)],
            b"outside\n",
        )?;
        assert!(o.status.success());
    }
    Ok(())
}

// upstream=t0091
#[test]
fn diagnostic_artifacts_and_exclusive_creation() -> Result {
    let root = fixture()?;
    let p = root.path();
    for (program, dir) in [("git", "oracle"), (NATIVE, "native")] {
        let args = ["bugreport", "--diagnose=stats", "-s", "sample", "-o", dir];
        ok(command(program, p).args(args))?;
        let report = p.join(dir).join("git-bugreport-sample.txt");
        let bytes = fs::read(&report)?;
        assert!(String::from_utf8_lossy(&bytes).contains("[System Info]"));
        let o = command(program, p)
            .args(["bugreport", "-s", "sample", "-o", dir])
            .output()?;
        assert_eq!(o.status.code(), Some(128));
        assert_eq!(fs::read(report)?, bytes);
        ok(command(program, p).args(["diagnose", "-s", "other", "-o", dir]))?;
        for name in ["sample", "other"] {
            let zip = fs::read(p.join(dir).join(format!("git-diagnostics-{name}.zip")))?;
            assert!(zip.starts_with(b"PK\x03\x04"));
            assert!(!zip.windows(11).any(|v| v == b".git/config"));
            for entry in ["diagnostics.log", "packs-local.txt", "objects-local.txt"] {
                assert!(zip.windows(entry.len()).any(|v| v == entry.as_bytes()));
            }
        }
        ok(command(program, p).args(["bugreport", "--diagnose=all", "-s", "full", "-o", dir]))?;
        let path = p.join(dir).join("git-diagnostics-full.zip");
        let full = fs::read(&path)?;
        for entry in [".git/config", ".git/HEAD"] {
            assert!(full.windows(entry.len()).any(|v| v == entry.as_bytes()));
        }
        #[cfg(unix)]
        if program == NATIVE {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(path)?.permissions().mode() & 0o077, 0);
        }
    }
    for args in [["bugreport", "--false"], ["diagnose", "--mode=bad"]] {
        assert_eq!(compare(p, &args, &[], b"")?.status.code(), Some(129));
    }
    Ok(())
}

// upstream=t0210
// upstream=t0212
#[test]
fn trace_records_include_command_and_exit_status() -> Result {
    let root = fixture()?;
    for program in ["git", NATIVE] {
        let path = root.path().join(if program == "git" {
            "oracle.json"
        } else {
            "native.json"
        });
        for _ in 0..2 {
            ok(command(program, root.path())
                .env("GIT_TRACE2_EVENT", &path)
                .args(["rev-parse", "--show-prefix"]))?;
        }
        let events = fs::read_to_string(path)?;
        assert_eq!(events.matches(r#""event":"cmd_name""#).count(), 2);
    }
    for (target, marker, exit) in [
        ("GIT_TRACE2", "cmd_name config", "code:1"),
        ("GIT_TRACE2_EVENT", r#""event":"cmd_name""#, r#""code":1"#),
    ] {
        for program in ["git", NATIVE] {
            let o = command(program, root.path())
                .env(target, "1")
                .env("GIT_TRACE2_BRIEF", "1")
                .args([
                    "-c",
                    "example.key=private",
                    "config",
                    "--get",
                    "example.missing",
                ])
                .output()?;
            assert_eq!(o.status.code(), Some(1));
            let log = String::from_utf8(o.stderr)?;
            assert!(log.contains(marker) && log.contains(exit), "{log}");
            if program == NATIVE {
                assert!(!log.contains("private"));
            }
        }
    }
    Ok(())
}

// upstream=t0500
#[test]
fn short_prune_has_no_delayed_progress() -> Result {
    let root = fixture()?;
    for flag in ["--progress", "--no-progress"] {
        let args = ["prune", "--dry-run", flag];
        let expected = git(root.path(), &args)?;
        let actual = ok(command(NATIVE, root.path()).args(args))?;
        assert_eq!(expected.stderr, actual.stderr);
    }
    Ok(())
}

// upstream=t1900
#[test]
fn repo_info_formats_paths_and_extensions() -> Result {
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
                &["rev-parse", "--show-object-format", "--show-ref-format"],
            )?;
            let args = [
                "repo",
                "info",
                "-z",
                "object.format",
                "references.format",
                "object.format",
            ];
            let o = ok(command(NATIVE, p).args(args))?;
            assert_eq!(
                o.stdout,
                format!(
                    "object.format\n{hash}\0references.format\n{refs}\0object.format\n{hash}\0"
                )
                .as_bytes()
            );
            if command("git", p)
                .args(["repo", "info", "--keys"])
                .output()?
                .status
                .success()
            {
                same(p, &args)?;
                same(p, &["repo", "info", "--format=lines", "-z", "layout.bare"])?;
                same(p, &["repo", "info", "-z", "--format=lines", "layout.bare"])?;
                same(p, &["repo", "info", "--all"])?;
                same(p, &["repo", "info", "--keys", "--format=nul"])?;
                assert_eq!(
                    compare(
                        p,
                        &["repo", "info", "object.format", "unknown", "layout.bare"],
                        &[],
                        b""
                    )?
                    .status
                    .code(),
                    Some(255)
                );
            } else {
                eprintln!("Git lacks repo info, using explicit format contract");
            }
        }
    }
    let root = fixture()?;
    let p = root.path();
    for (version, setting, status) in [
        (0, "unknown = yes", 0),
        (0, "partialClone = origin", 0),
        (0, "preciousObjects = bad", 128),
        (0, "objectFormat = sha1", 128),
        (1, "unknown = yes", 128),
        (1, "objectFormat = bogus", 128),
        (1, "refStorage = unknown", 128),
        (2, "noop = yes", 128),
    ] {
        fs::write(
            p.join(".git/config"),
            format!("[core]\nrepositoryFormatVersion={version}\n[extensions]\n{setting}\n"),
        )?;
        let o = compare(p, &["rev-parse", "--show-object-format"], &[], b"")?;
        assert_eq!(o.status.code(), Some(status), "{version} {setting}");
    }
    Ok(())
}

#[test]
fn explicit_paths_from_outside_the_checkout() -> Result {
    let root = tempdir()?;
    let p = root.path();
    git(p, &["init", "-q", "-b", "trunk", "checkout"])?;
    fs::write(p.join("checkout/item"), "new")?;
    for args in [
        &["status", "--porcelain"][..],
        &[
            "rev-parse",
            "--git-dir",
            "--git-common-dir",
            "--show-cdup",
            "--is-inside-work-tree",
        ],
        &["config", "--show-origin", "--get", "core.bare"],
    ] {
        let mut full = vec!["--git-dir=checkout/.git", "--work-tree=checkout"];
        full.extend(args);
        same(p, &full)?;
    }
    ok(command(NATIVE, p).args([
        "--git-dir",
        "checkout/.git",
        "--work-tree",
        "checkout",
        "add",
        "item",
    ]))?;
    assert_eq!(git(&p.join("checkout"), &["show", ":item"])?.stdout, b"new");
    same(
        p,
        &[
            "--git-dir=checkout/.git",
            "--work-tree=checkout",
            "ls-files",
        ],
    )?;
    let o = compare(
        p,
        &["config", "--show-scope", "core.bare"],
        &[("GIT_CONFIG", "checkout/.git/config")],
        b"",
    )?;
    assert_eq!(o.stdout, b"command\tfalse\n");
    let o = compare(p, &["--unknown-pwr-option", "status"], &[], b"")?;
    assert_eq!(o.status.code(), Some(129));
    Ok(())
}

#[test]
fn append_and_report_interruption_preserves_previous_state() -> Result {
    let root = fixture()?;
    let p = root.path();
    let config = p.join(".git/config");
    let before = fs::read(&config)?;
    let args = ["config", "--add", "example.entry", "one"];
    let lock = p.join(".git/config.lock");
    fs::write(&lock, b"another writer")?;
    assert!(!command(NATIVE, p).args(args).output()?.status.success());
    assert_eq!(fs::read(&lock)?, b"another writer");
    fs::remove_file(&lock)?;
    let interrupted = command(NATIVE, p)
        .env("RGIT_FAILPOINT", "config.before-publish:error")
        .args(args)
        .output()?;
    assert!(!interrupted.status.success());
    assert_eq!(fs::read(config)?, before);
    assert!(!lock.exists());
    ok(command(NATIVE, p).args(args))?;
    assert_eq!(
        git(p, &["config", "--get-all", "example.entry"])?.stdout,
        b"one\n"
    );
    let args = ["bugreport", "-s", "retry"];
    let interrupted = command(NATIVE, p)
        .env("RGIT_FAILPOINT", "lock.before-rename:error")
        .args(args)
        .output()?;
    assert!(!interrupted.status.success());
    assert!(!p.join("git-bugreport-retry.txt").exists());
    assert!(!p.join("git-bugreport-retry.txt.lock").exists());
    ok(command(NATIVE, p).args(args))?;
    assert!(p.join("git-bugreport-retry.txt").is_file());
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn apfs_mapped_edit_survives_append_and_diagnostics() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for phase in ["live", "final-unmap"] {
        let root = fixture()?;
        let p = root.path();
        let original = vec![65u8; 8192];
        fs::write(p.join("mapped"), &original)?;
        git(p, &["add", "mapped"])?;
        let mut gate = command("python3", p);
        gate.arg(&helper).arg(p).arg(phase);
        for args in [
            &["config", "--add", "example.entry", "apfs"][..],
            &["bugreport", "--diagnose", "-s", "mapped"],
        ] {
            gate.arg("::command::").arg(NATIVE).args(args);
        }
        let result = String::from_utf8(ok(&mut gate)?.stdout)?;
        if result.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
            eprintln!("{result}");
            continue;
        }
        assert!(result.contains("STATUS PASS APFS"), "{result}");
        assert_eq!(result.matches("RESULT 0 ").count(), 2, "{result}");
        assert_eq!(fs::read(p.join("mapped"))?, vec![64u8; 8192]);
        assert_eq!(git(p, &["show", ":mapped"])?.stdout, original);
        assert_eq!(git(p, &["config", "example.entry"])?.stdout, b"apfs\n");
        assert!(p.join("git-diagnostics-mapped.zip").exists());
    }
    Ok(())
}

#[test]
fn bare_repository_location_and_protected_policy() -> Result {
    let root = tempdir()?;
    let p = root.path();
    git(p, &["init", "-q", "--bare"])?;
    let info = [
        "repo",
        "info",
        "path.gitdir.relative",
        "path.commondir.relative",
    ];
    assert_eq!(
        ok(command(NATIVE, p).args(info))?.stdout,
        b"path.gitdir.relative=./\npath.commondir.relative=./\n"
    );
    if command("git", p).args(info).output()?.status.success() {
        same(p, &info)?;
    }
    let denied = [
        "-c",
        "safe.bareRepository=explicit",
        "rev-parse",
        "--git-dir",
    ];
    assert_eq!(compare(p, &denied, &[], b"")?.status.code(), Some(128));
    same(
        p,
        &[
            "--git-dir=.",
            "-c",
            "safe.bareRepository=explicit",
            "rev-parse",
            "--git-dir",
        ],
    )?;
    same(p, &["--bare", "rev-parse", "--is-bare-repository"])?;
    Ok(())
}

#[test]
fn modern_config_filters_and_atomic_replacement() -> Result {
    let root = fixture()?;
    let p = root.path();
    for args in [
        &["config"][..],
        &["config", "get"],
        &["config", "set", "demo.value"],
        &["config", "--add", "demo.value"],
        &["config", "unset"],
        &["config", "list", "extra"],
    ] {
        assert_eq!(compare(p, args, &[], b"")?.status.code(), Some(129));
    }
    for value in ["one", "two"] {
        ok(command(NATIVE, p).args(["config", "set", "--append", "demo.value", value]))?;
    }
    for args in [
        &["config", "get", "--all", "--show-names", "-z", "demo.value"][..],
        &["config", "get", "--value=one", "demo.value"],
        &["config", "get", "--regexp", "^demo"],
        &[
            "config",
            "get",
            "--regexp",
            "--all",
            "--show-names",
            "^demo",
        ],
        &[
            "config",
            "get",
            "--show-names",
            "--default=fallback",
            "demo.missing",
        ],
        &[
            "-c",
            "http.sslVerify=no",
            "-c",
            "http.https://example.invalid/path/.sslVerify=yes",
            "config",
            "get",
            "--url=https://example.invalid/path/child",
            "--bool",
            "http.sslVerify",
        ],
    ] {
        same(p, args)?;
    }
    let config = p.join(".git/config");
    let original = fs::read(&config)?;
    let rejected = ["config", "set", "demo.value", "three"];
    for program in ["git", NATIVE] {
        let result = command(program, p).args(rejected).output()?;
        assert_eq!(result.status.code(), Some(5));
        assert_eq!(fs::read(&config)?, original);
    }
    ok(command(NATIVE, p).args(["config", "set", "--all", "demo.value", "three"]))?;
    assert_eq!(
        git(p, &["config", "--get-all", "demo.value"])?.stdout,
        b"three\n"
    );
    for value in ["a", "b"] {
        ok(command(NATIVE, p).args([
            "config",
            "set",
            "--file",
            "alternate",
            "--append",
            "other.values",
            value,
        ]))?;
    }
    same(
        p,
        &[
            "config",
            "get",
            "--file",
            "alternate",
            "--all",
            "other.values",
        ],
    )?;
    ok(command(NATIVE, p).args([
        "config",
        "unset",
        "--file",
        "alternate",
        "--all",
        "other.values",
    ]))?;
    assert_eq!(
        compare(
            p,
            &["config", "--file", "alternate", "other.values"],
            &[],
            b""
        )?
        .status
        .code(),
        Some(1)
    );
    Ok(())
}

#[test]
fn help_filters_and_disabled_advice() -> Result {
    let root = fixture()?;
    let p = root.path();
    fs::write(p.join("new"), "text")?;
    same(p, &["--no-advice", "status"])?;
    for args in [
        &["--no-advice", "add"][..],
        &["-c", "advice.addEmptyPathspec=false", "add"],
    ] {
        let o = compare(p, args, &[], b"")?;
        assert_eq!(o.stderr, b"Nothing specified, nothing added.\n");
        assert!(git(p, &["ls-files"])?.stdout.is_empty());
    }
    same(
        p,
        &["-c", "alias.current=config get", "current", "core.bare"],
    )?;
    for hide in [false, true] {
        let mut args = vec![
            "-c",
            "alias.probealias=status",
            "help",
            "--all",
            "--no-external-commands",
        ];
        if hide {
            args.push("--no-aliases");
        }
        for program in ["git", NATIVE] {
            let output = String::from_utf8(ok(command(program, p).args(&args))?.stdout)?;
            assert!(output.contains("status"));
            assert_eq!(output.contains("probealias"), !hide);
        }
    }
    Ok(())
}

#[test]
fn trace_targets_use_global_includes_and_stop_at_directory_limit() -> Result {
    let root = fixture()?;
    let p = root.path();
    fs::write(p.join("empty-global"), "[include]\npath = tracing\n")?;
    fs::write(p.join("tracing"), "[trace2]\neventTarget = 1\n")?;
    for (program, name) in [("git", "oracle-events"), (NATIVE, "events")] {
        let o = ok(command(program, p).args(["rev-parse", "--git-dir"]))?;
        assert!(String::from_utf8(o.stderr)?.contains(r#""event":"cmd_name""#));
        let o = ok(command(program, p)
            .env("GIT_TRACE2_EVENT", "0")
            .args(["rev-parse", "--git-dir"]))?;
        assert!(o.stderr.is_empty());
        let dir = p.join(name);
        fs::create_dir(&dir)?;
        for _ in 0..8 {
            ok(command(program, p)
                .env("GIT_TRACE2_EVENT", &dir)
                .env("GIT_TRACE2_MAX_FILES", "5")
                .args(["rev-parse", "--git-dir"]))?;
        }
        let marker = dir.join("git-trace2-discard");
        let events = fs::read_to_string(marker)?;
        assert_eq!(events.matches(r#""event":"too_many_files""#).count(), 1);
        assert!(fs::read_dir(dir)?.count() <= 6);
    }
    Ok(())
}

#[test]
fn configured_commit_targets_include_linked_worktrees() -> Result {
    let root = tempdir()?;
    let p = root.path();
    git(p, &["init", "-q", "-b", "trunk", "primary"])?;
    git(
        p,
        &["-C", "primary", "commit", "-qm", "seed", "--allow-empty"],
    )?;
    git(
        p,
        &[
            "-C",
            "primary",
            "worktree",
            "add",
            "-q",
            "-b",
            "topic",
            "../secondary",
        ],
    )?;
    let primary = p.join("primary");
    let secondary = p.join("secondary");
    fs::create_dir(secondary.join("nested"))?;
    for path in [&primary, &secondary, &secondary.join("nested")] {
        same(
            path,
            &[
                "rev-parse",
                "--git-common-dir",
                "--show-toplevel",
                "--show-prefix",
            ],
        )?;
        if command("git", path)
            .args(["repo", "info", "--keys"])
            .output()?
            .status
            .success()
        {
            same(path, &["repo", "info", "--all"])?;
        }
    }
    let args = [
        "-c",
        "set.repo=secondary",
        "-c",
        "set.repo=primary",
        "for-each-repo",
        "--config=set.repo",
    ];
    let mut commit = args.to_vec();
    commit.extend(["commit", "--allow-empty", "-m", "one multiword subject"]);
    ok(command(NATIVE, p).args(commit))?;
    let mut log = args.to_vec();
    log.extend(["--", "log", "-1", "--format=%s"]);
    let o = compare(p, &log, &[], b"")?;
    assert_eq!(o.stdout, b"one multiword subject\none multiword subject\n");
    for dir in [primary, secondary] {
        assert_eq!(git(&dir, &["rev-list", "--count", "HEAD"])?.stdout, b"2\n");
    }
    Ok(())
}
