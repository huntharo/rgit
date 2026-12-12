//! PWR-654. Independent fixtures from the clean-room catalog. C Git reads
//! both resulting repositories so identical command output alone cannot pass.
use crate::support::{Result, git, git_command};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

fn command(dir: &Path, native: bool) -> Command {
    let mut cmd = git_command(dir);
    if native {
        let mut rgit = Command::new(env!("CARGO_BIN_EXE_rgit"));
        rgit.current_dir(dir);
        for (key, value) in cmd.get_envs() {
            if let Some(value) = value {
                rgit.env(key, value);
            } else {
                rgit.env_remove(key);
            }
        }
        cmd = rgit;
    }
    cmd.env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_ALLOW_PROTOCOL")
        .env_remove("GIT_TEST_ASSUME_DIFFERENT_OWNER");
    cmd
}

fn run(dir: &Path, native: bool, args: &[&str]) -> Result<Vec<u8>> {
    let out = command(dir, native)
        .args(["-c", "protocol.file.allow=always"])
        .args(args)
        .output()?;
    assert!(
        out.status.success(),
        "{dir:?} {args:?} native={native}: {out:?}"
    );
    Ok(out.stdout)
}

fn init(base: &Path, name: &str) -> Result<PathBuf> {
    git(base, &["init", "-q", "-b", "main", name])?;
    Ok(base.join(name))
}

fn commit(dir: &Path, content: &str) -> Result<Vec<u8>> {
    fs::write(dir.join("payload"), content)?;
    git(dir, &["add", "payload"])?;
    git(dir, &["commit", "-qm", content])?;
    Ok(git(dir, &["rev-parse", "HEAD"])?.stdout)
}

fn module(dir: &Path, native: bool, source: &Path, name: &str) -> Result {
    let url = dunce::canonicalize(source)?
        .display()
        .to_string()
        .replace('\\', "/");
    run(dir, native, &["submodule", "add", &url, name])?;
    git(dir, &["commit", "-qm", "add child"])?;
    Ok(())
}

// upstream=t7400
#[test]
fn nested_registration_and_absorbed_checkout() -> Result {
    let tmp = tempfile::tempdir()?;
    let leaf = init(tmp.path(), "leaf")?;
    let tip = commit(&leaf, "nested")?;
    let mid = init(tmp.path(), "mid")?;
    module(&mid, false, &leaf, "child")?;
    let mut states = Vec::new();
    for native in [false, true] {
        let dir = init(tmp.path(), if native { "actual" } else { "expected" })?;
        module(&dir, native, &mid, "component")?;
        let work = dir.join("component");
        let absorbed = dir.join(".git/modules/component");
        assert!(work.join(".git").is_file() && absorbed.join("HEAD").is_file());
        let stage = git(&dir, &["ls-files", "--stage"])?.stdout;
        run(&dir, native, &["submodule", "deinit", "--force", "--all"])?;
        assert!(absorbed.join("HEAD").is_file() && !work.join(".git").exists());
        let inactive = run(&dir, native, &["submodule", "status"])?;
        assert_eq!(inactive.first(), Some(&b'-'));
        run(&dir, native, &["submodule", "init"])?;
        let url = git(&dir, &["config", "submodule.component.url"])?.stdout;
        git(&dir, &["config", "submodule.component.url", "stale"])?;
        run(&dir, native, &["submodule", "sync"])?;
        assert_eq!(
            git(&dir, &["config", "submodule.component.url"])?.stdout,
            url
        );
        run(
            &dir,
            native,
            &["submodule", "update", "--init", "--recursive", "--checkout"],
        )?;
        assert_eq!(
            git(&work.join("child"), &["rev-parse", "HEAD"])?.stdout,
            tip
        );
        let status = run(&dir, native, &["submodule", "status", "--recursive"])?;
        assert_eq!(
            status,
            git(&dir, &["submodule", "status", "--recursive"])?.stdout
        );
        states.push((stage, inactive, url, status));
    }
    assert_eq!(states[0], states[1]);
    Ok(())
}

// upstream=t7400
#[test]
fn invalid_module_metadata_never_registers() -> Result {
    let tmp = tempfile::tempdir()?;
    let dir = init(tmp.path(), "parent")?;
    let id = String::from_utf8(commit(&dir, "base")?)?;
    git(
        &dir,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},component", id.trim()),
        ],
    )?;
    let before = fs::read(dir.join(".git/config"))?;
    for (name, path, url) in [
        ("child", "../outside", "./local"),
        ("../outside", "component", "./local"),
        ("child", "-option", "./local"),
        ("child", "component", "-option"),
        ("child", "component", "helper::invalid"),
        ("child", "component", "ssh://-option.invalid/repo"),
    ] {
        fs::write(
            dir.join(".gitmodules"),
            format!("[submodule \"{name}\"]\n path = {path}\n url = {url}\n"),
        )?;
        // Git may register some URLs that rgit deliberately rejects. Neither
        // implementation should populate a checkout with transports disabled.
        let oracle = git_command(&dir)
            .env("GIT_ALLOW_PROTOCOL", "")
            .args(["submodule", "update", "--init"])
            .output()?;
        assert!(!oracle.status.success(), "{name} {path} {url}: {oracle:?}");
        fs::write(dir.join(".git/config"), &before)?;
        let out = command(&dir, true).args(["submodule", "init"]).output()?;
        assert!(!out.status.success(), "{name} {path} {url}: {out:?}");
        assert_eq!(fs::read(dir.join(".git/config"))?, before);
        assert!(!dir.join("component/.git").exists());
    }
    Ok(())
}

// upstream=t7406
#[test]
fn update_strategies_follow_cached_and_remote_tips() -> Result {
    let tmp = tempfile::tempdir()?;
    for strategy in ["--checkout", "--merge", "--rebase"] {
        let base = init(tmp.path(), &strategy[2..])?;
        let src = init(&base, "source")?;
        let first = commit(&src, "one")?;
        let parents = [init(&base, "expected")?, init(&base, "actual")?];
        for dir in &parents {
            module(dir, false, &src, "dep")?;
        }
        let second = commit(&src, "two")?;
        for (native, dir) in [false, true].into_iter().zip(&parents) {
            let work = dir.join("dep");
            run(
                dir,
                native,
                &["submodule", "update", "--remote", "--no-fetch", strategy],
            )?;
            assert_eq!(git(&work, &["rev-parse", "HEAD"])?.stdout, first);
            run(dir, native, &["submodule", "update", "--remote", strategy])?;
            assert_eq!(git(&work, &["rev-parse", "HEAD"])?.stdout, second);
            let attached = git_command(&work)
                .args(["symbolic-ref", "-q", "HEAD"])
                .output()?
                .status;
            assert_eq!(attached.success(), strategy != "--checkout");
            fs::write(work.join("payload"), "dirty")?;
            run(
                dir,
                native,
                &["submodule", "update", "--force", "--checkout", "--no-fetch"],
            )?;
            assert_eq!(git(&work, &["rev-parse", "HEAD"])?.stdout, first);
            assert_eq!(fs::read(work.join("payload"))?, b"one");
            assert!(
                git(&dir.join("dep"), &["status", "--porcelain"])?
                    .stdout
                    .is_empty()
            );
        }
    }
    Ok(())
}

// upstream=t7408
#[test]
fn reference_clones_borrow_or_dissociate() -> Result {
    let tmp = tempfile::tempdir()?;
    let src = init(tmp.path(), "source")?;
    commit(&src, "one")?;
    let tip = commit(&src, "two")?;
    let path = dunce::canonicalize(&src)?
        .display()
        .to_string()
        .replace('\\', "/");
    let url = format!(
        "file://{}{path}",
        if path.starts_with('/') { "" } else { "/" }
    );
    for add in [true, false] {
        for dissociate in [false, true] {
            for native in [false, true] {
                let dir = init(tmp.path(), &format!("parent-{add}-{dissociate}-{native}"))?;
                let mut args = vec![
                    "submodule",
                    if add { "add" } else { "update" },
                    "--reference",
                    &path,
                ];
                if dissociate {
                    args.push("--dissociate");
                }
                if add {
                    args.extend([url.as_str(), "dep"]);
                } else {
                    fs::write(
                        dir.join(".gitmodules"),
                        format!("[submodule \"dep\"]\n path = dep\n url = {url}\n"),
                    )?;
                    git(
                        &dir,
                        &[
                            "update-index",
                            "--add",
                            "--cacheinfo",
                            &format!("160000,{},dep", String::from_utf8_lossy(&tip).trim()),
                        ],
                    )?;
                    args.extend(["--init", "--depth", "1"]);
                }
                run(&dir, native, &args)?;
                let work = dir.join("dep");
                assert_eq!(git(&work, &["rev-parse", "HEAD"])?.stdout, tip);
                if !add {
                    assert_eq!(git(&work, &["rev-list", "--count", "HEAD"])?.stdout, b"1\n");
                }
                let alt = dir.join(".git/modules/dep/objects/info/alternates");
                if dissociate {
                    assert!(!alt.exists());
                } else {
                    let line = fs::read_to_string(alt)?;
                    assert_eq!(
                        fs::canonicalize(line.trim())?,
                        src.join(".git/objects").canonicalize()?
                    );
                }
                git(&work, &["fsck", "--strict"])?;
            }
        }
    }
    Ok(())
}

// upstream=t0004
#[cfg(unix)]
#[test]
fn unwritable_destinations_preserve_index_and_refs() -> Result {
    use std::os::unix::fs::PermissionsExt;
    fn no_locks(dir: &Path) -> Result {
        for item in fs::read_dir(dir)? {
            let item = item?;
            assert!(
                !item.file_name().as_encoded_bytes().ends_with(b".lock"),
                "{item:?}"
            );
            if item.file_type()?.is_dir() {
                no_locks(&item.path())?;
            }
        }
        Ok(())
    }
    let tmp = tempfile::tempdir()?;
    for (blocked, args) in [
        (".git/objects", &["add", "payload"][..]),
        (".git/refs/heads", &["branch", "topic"]),
        (".git", &["add", "payload"]),
        ("tree", &["checkout-index", "tree/file"]),
    ] {
        for native in [false, true] {
            let fixture = tempfile::tempdir_in(tmp.path())?;
            let dir = init(fixture.path(), "repo")?;
            fs::create_dir(dir.join("tree"))?;
            fs::write(dir.join("tree/file"), "restore")?;
            git(&dir, &["add", "tree/file"])?;
            let tip = commit(&dir, "one")?;
            fs::remove_file(dir.join("tree/file"))?;
            fs::write(dir.join("payload"), "modified")?;
            let index = fs::read(dir.join(".git/index"))?;
            let dest = dir.join(blocked);
            let saved = fs::metadata(&dest)?.permissions();
            fs::set_permissions(&dest, fs::Permissions::from_mode(0o555))?;
            let probe = dest.join("permission-probe");
            if fs::write(&probe, b"").is_ok() {
                fs::set_permissions(&dest, saved)?;
                eprintln!("SKIP chmod ineffective for this user");
                return Ok(());
            }
            let output = command(&dir, native).args(args).output();
            fs::set_permissions(&dest, saved)?;
            let output = output?;
            assert!(
                !output.status.success() && !output.stderr.is_empty(),
                "{blocked} {native}: {output:?}"
            );
            assert_eq!(fs::read(dir.join(".git/index"))?, index);
            assert_eq!(git(&dir, &["rev-parse", "HEAD"])?.stdout, tip);
            assert!(!dir.join(".git/refs/heads/topic").exists());
            assert!(!dir.join("tree/file").exists());
            no_locks(&dir)?;
            git(&dir, &["fsck", "--strict"])?;
            // A read-only index file can still be replaced through a
            // writable parent. Denying creation of index.lock above cannot.
            if blocked == ".git" {
                fs::set_permissions(dir.join(".git/index"), fs::Permissions::from_mode(0o444))?;
            }
            run(&dir, native, args)?;
            if blocked == ".git" {
                assert_eq!(
                    git(&dir, &["cat-file", "blob", ":payload"])?.stdout,
                    b"modified"
                );
            }
            no_locks(&dir)?;
        }
    }
    Ok(())
}

// upstream=t0050
#[test]
fn filesystem_spelling_and_init_probes() -> Result {
    let tmp = tempfile::tempdir()?;
    let oracle = init(tmp.path(), "expected")?;
    let actual = tmp.path().join("actual");
    run(tmp.path(), true, &["init", "-b", "main", "actual"])?;
    for key in [
        "core.ignorecase",
        "core.precomposeunicode",
        "core.filemode",
        "core.symlinks",
    ] {
        let args = [
            "config",
            "--bool",
            "--default",
            if matches!(key, "core.symlinks" | "core.filemode") {
                "true"
            } else {
                "false"
            },
            key,
        ];
        assert_eq!(
            git(&actual, &args)?.stdout,
            git(&oracle, &args)?.stdout,
            "{key}"
        );
    }
    for (dir, native) in [(&oracle, false), (&actual, true)] {
        fs::write(dir.join("Mixed"), "one")?;
        fs::write(dir.join("café"), "unicode")?;
        run(dir, native, &["add", "Mixed", "café"])?;
        if dir.join("mixed").exists() {
            fs::write(dir.join("mixed"), "two")?;
            run(dir, native, &["add", "Mixed"])?;
        } else {
            fs::write(dir.join("mixed"), "two")?;
            run(dir, native, &["add", "mixed"])?;
        }
        let nfd = "cafe\u{301}";
        if !dir.join(nfd).exists() {
            fs::write(dir.join(nfd), "distinct")?;
            run(dir, native, &["add", nfd])?;
        } else {
            fs::write(dir.join(nfd), "same")?;
            run(dir, native, &["add", "café"])?;
        }
    }
    assert_eq!(
        git(&actual, &["ls-files", "--stage"])?.stdout,
        git(&oracle, &["ls-files", "--stage"])?.stdout
    );
    Ok(())
}

// upstream=t0050
#[cfg(unix)]
#[test]
fn executable_and_symlink_index_modes() -> Result {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let tmp = tempfile::tempdir()?;
    let mut states = Vec::new();
    for native in [false, true] {
        let dir = init(tmp.path(), if native { "actual" } else { "expected" })?;
        fs::write(dir.join("script"), "text")?;
        symlink("script", dir.join("link"))?;
        run(&dir, native, &["add", "script", "link"])?;
        let mut modes = vec![git(&dir, &["ls-files", "-s"])?.stdout];
        fs::set_permissions(dir.join("script"), fs::Permissions::from_mode(0o755))?;
        for flag in ["false", "true"] {
            git(&dir, &["config", "core.filemode", flag])?;
            run(&dir, native, &["add", "script"])?;
            modes.push(git(&dir, &["ls-files", "-s"])?.stdout);
        }
        assert_eq!(modes[0], modes[1]);
        assert_ne!(modes[1], modes[2]);
        git(&dir, &["config", "core.symlinks", "false"])?;
        fs::remove_file(dir.join("link"))?;
        run(&dir, native, &["checkout-index", "link"])?;
        assert!(dir.join("link").symlink_metadata()?.is_file());
        assert_eq!(fs::read(dir.join("link"))?, b"script");
        fs::write(dir.join("link"), "changed-target")?;
        run(&dir, native, &["add", "link"])?;
        modes.push(git(&dir, &["ls-files", "-s"])?.stdout);
        // Exercise the streaming path with an emulated link as well.
        git(&dir, &["config", "core.bigFileThreshold", "1"])?;
        fs::write(dir.join("link"), "streamed-target")?;
        run(&dir, native, &["add", "link"])?;
        modes.push(git(&dir, &["ls-files", "-s"])?.stdout);
        git(&dir, &["commit", "-qm", "snapshot"])?;
        fs::remove_file(dir.join("link"))?;
        run(&dir, native, &["reset", "--hard", "HEAD"])?;
        assert!(dir.join("link").symlink_metadata()?.is_file());
        assert_eq!(fs::read(dir.join("link"))?, b"streamed-target");
        assert!(run(&dir, native, &["status", "--porcelain"])?.is_empty());
        states.push(modes);
    }
    assert_eq!(states[0], states[1]);
    Ok(())
}

// upstream=t0033
#[cfg(unix)]
#[test]
fn only_protected_directory_exceptions_admit_foreign_repositories() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let main = init(&root, "main")?;
    commit(&main, "base")?;
    git(&root, &["init", "--bare", "bare"])?;
    let linked = root.join("linked");
    git(
        &main,
        &["worktree", "add", "--detach", &linked.display().to_string()],
    )?;
    for dir in [main, linked, root.join("bare")] {
        git(&dir, &["config", "safe.directory", "*"])?;
        let exact = format!("safe.directory={}", dir.display());
        let slash = format!("{exact}/");
        let subtree = format!("safe.directory={}/*", root.display());
        let params = format!("'safe.directory'='{}'", dir.display());
        let global = root.join("protected.gitconfig");
        fs::write(
            &global,
            format!("[safe]\n\tdirectory = {}\n", dir.display()),
        )?;
        for native in [false, true] {
            for counted in [false, true] {
                let mut cmd = command(&dir, native);
                cmd.env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1");
                if counted {
                    cmd.env("GIT_CONFIG_COUNT", "1")
                        .env("GIT_CONFIG_KEY_0", "safe.directory")
                        .env("GIT_CONFIG_VALUE_0", &dir);
                } else {
                    cmd.env("GIT_CONFIG_GLOBAL", &global);
                }
                let out = cmd.arg("for-each-ref").output()?;
                assert!(
                    out.status.success(),
                    "{dir:?} native={native} counted={counted}: {out:?}"
                );
            }
        }
        for (options, env, allowed) in [
            (vec![], None, false),
            (vec!["-c", &exact], None, true),
            (vec!["-c", &slash], None, true),
            (vec!["-c", &subtree], None, true),
            (vec!["-c", "safe.directory=*"], None, true),
            (
                vec!["-c", "safe.directory=*", "-c", "safe.directory="],
                None,
                false,
            ),
            (vec![], Some(params.as_str()), true),
            (vec!["-c", "safe.directory="], Some(params.as_str()), false),
        ] {
            for native in [false, true] {
                let mut cmd = command(&dir, native);
                cmd.env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1");
                if let Some(value) = env {
                    cmd.env("GIT_CONFIG_PARAMETERS", value);
                }
                let out = cmd.args(&options).arg("for-each-ref").output()?;
                assert_eq!(
                    out.status.success(),
                    allowed,
                    "{dir:?} {options:?} {env:?} native={native}: {out:?}"
                );
                if !allowed {
                    assert!(
                        String::from_utf8_lossy(&out.stderr).contains("dubious ownership"),
                        "{out:?}"
                    );
                }
            }
        }
    }
    Ok(())
}

fn feed(mut cmd: Command, input: &[u8]) -> Result<Output> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing stdin")?
        .write_all(input)?;
    Ok(child.wait_with_output()?)
}

// upstream=t9306
#[test]
fn signed_tag_policies_round_trip() -> Result {
    let tmp = tempfile::tempdir()?;
    for hash in ["sha1", "sha256"] {
        let source = init(tmp.path(), hash)?;
        let init_repo = || -> Result<tempfile::TempDir> {
            let repo = tempfile::tempdir_in(&source)?;
            git(repo.path(), &["init", "-q", "--object-format", hash])?;
            Ok(repo)
        };
        let repo = init_repo()?;
        let id = String::from_utf8(commit(repo.path(), "base")?)?;
        for format in ["SSH SIGNATURE", "PGP SIGNATURE", "SIGNED MESSAGE"] {
            let tag = format!(
                "object {}\ntype commit\ntag release\ntagger Test <test@example.invalid> 1700000000 +0000\n\ntext\n-----BEGIN {format}-----\nfixture\n-----END {format}-----\n",
                id.trim()
            );
            let mut cmd = git_command(repo.path());
            cmd.args(["hash-object", "-w", "-t", "tag", "--stdin"]);
            let oid = String::from_utf8(feed(cmd, tag.as_bytes())?.stdout)?;
            git(
                repo.path(),
                &["update-ref", "refs/tags/release", oid.trim()],
            )?;
            let stream = git(
                repo.path(),
                &["fast-export", "--signed-tags=verbatim", "--all"],
            )?
            .stdout;
            for policy in ["verbatim", "strip", "warn-strip", "warn-verbatim", "abort"] {
                let flag = format!("--signed-tags={policy}");
                for importing in [true, false] {
                    let mut results = Vec::new();
                    for native in [false, true] {
                        let dest = init_repo()?;
                        let out = if importing {
                            let mut cmd = command(dest.path(), native);
                            cmd.args(["fast-import", "--quiet", &flag]);
                            feed(cmd, &stream)?
                        } else {
                            let out = command(repo.path(), native)
                                .args(["fast-export", "--all", &flag])
                                .output()?;
                            if out.status.success() {
                                let mut cmd = git_command(dest.path());
                                cmd.args(["fast-import", "--quiet"]);
                                let imported = feed(cmd, &out.stdout)?;
                                assert!(imported.status.success(), "{imported:?}");
                            }
                            out
                        };
                        if !native
                            && importing
                            && String::from_utf8_lossy(&out.stderr).contains("unknown option")
                        {
                            eprintln!("SKIP C Git lacks fast-import --signed-tags");
                            break;
                        }
                        assert_eq!(
                            out.status.success(),
                            policy != "abort",
                            "{format} {policy} import={importing} native={native}: {out:?}"
                        );
                        if policy == "abort" {
                            assert!(
                                String::from_utf8_lossy(&out.stderr).contains("signed tag"),
                                "{out:?}"
                            );
                            assert!(git(dest.path(), &["for-each-ref"])?.stdout.is_empty());
                        } else {
                            let stored = git(dest.path(), &["cat-file", "tag", "release"])?.stdout;
                            assert_eq!(stored == tag.as_bytes(), !policy.ends_with("strip"));
                            assert_eq!(!out.stderr.is_empty(), policy.starts_with("warn"));
                            results.push((stored, out.stderr));
                        }
                    }
                    if !results.is_empty() {
                        assert_eq!(results[0], results[1], "{policy} {format}");
                    }
                }
            }
        }
    }
    Ok(())
}
