//! PWR-690. Independent fixtures and public Git CLI observations only.
use crate::support::{Result, git, git_command, rgit, same};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const FILE: &str = "protocol.file.allow=always";

fn commit(root: &Path, path: &str, text: &str) -> Result {
    fs::write(root.join(path), format!("{text}\n"))?;
    git(root, &["add", path])?;
    git(root, &["commit", "-m", text])?;
    Ok(())
}

fn init(root: &Path, hash: &str, name: &str) -> Result<PathBuf> {
    git(root, &["init", "-b", "main", "--object-format", hash, name])?;
    let path = root.join(name);
    git(&path, &["config", "user.name", "Test"])?;
    git(&path, &["config", "user.email", "test@example.invalid"])?;
    Ok(path)
}

fn setup(root: &Path, hash: &str) -> Result<PathBuf> {
    let source = init(root, hash, "source")?;
    commit(&source, "mapped", "needle one")?;
    let parent = init(root, hash, "parent")?;
    git(
        &parent,
        &[
            "-c",
            FILE,
            "submodule",
            "add",
            "--name",
            "component",
            "../source",
            "lib",
        ],
    )?;
    commit(&parent, "outer", "needle outside")?;
    git(&parent, &["branch", "base"])?;
    Ok(parent)
}

fn each(test: impl Fn(&Path) -> Result) -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        test(&setup(&dunce::canonicalize(tmp.path())?, hash)?)?;
    }
    Ok(())
}

fn run(root: &Path, args: &[&str]) -> Result<Output> {
    let out = rgit(root, args)?;
    assert!(out.status.success(), "{args:?}: {out:?}");
    Ok(out)
}

fn pin(parent: &Path, text: &str) -> Result {
    commit(&parent.join("lib"), "mapped", text)?;
    git(parent, &["add", "lib"])?;
    git(parent, &["commit", "-m", text])?;
    Ok(())
}

// Git observes both checkouts, including all stages of any conflicts.
fn compare(transition: impl Fn(&Path, bool) -> Result) -> Result {
    for hash in ["sha1", "sha256"] {
        let observe = |reference| -> Result<_> {
            let tmp = tempfile::tempdir()?;
            let p = setup(&dunce::canonicalize(tmp.path())?, hash)?;
            transition(&p, reference)?;
            Ok([
                git(&p, &["ls-files", "--stage"])?.stdout,
                git(&p, &["rev-parse", "HEAD^{tree}"])?.stdout,
                git(&p, &["status", "--porcelain"])?.stdout,
                git(&p, &["-C", "lib", "rev-parse", "HEAD"])?.stdout,
                fs::read(p.join("lib/mapped"))?,
            ])
        };
        let expected = observe(true)?;
        assert_eq!(observe(false)?, expected, "{hash}");
    }
    Ok(())
}

fn invoke(p: &Path, reference: bool, args: &[&str]) -> Result<Output> {
    if reference {
        Ok(git_command(p).args(args).output()?)
    } else {
        rgit(p, args)
    }
}

// upstream=t5815
#[test]
fn update_obeys_protocol_allowlist() -> Result {
    each(|p| {
        git(p, &["submodule", "deinit", "--all"])?;
        fs::remove_dir_all(p.join(".git/modules/component"))?;
        let args = [
            "-c",
            "protocol.file.allow=never",
            "submodule",
            "update",
            "--init",
        ];
        for reference in [true, false] {
            assert!(!invoke(p, reference, &args)?.status.success());
            assert!(!p.join("lib/.git").exists());
        }
        let out = Command::new(env!("CARGO_BIN_EXE_rgit"))
            .arg("-C")
            .arg(p)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", p.join("no-global"))
            .env("GIT_ALLOW_PROTOCOL", "file")
            .args(args)
            .output()?;
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            git(p, &["rev-parse", "HEAD:lib"])?.stdout,
            git(p, &["-C", "lib", "rev-parse", "HEAD"])?.stdout
        );
        Ok(())
    })
}

// upstream=t6041
#[test]
fn bisect_moves_pins_and_resets_without_moving_child() -> Result {
    compare(|p, reference| {
        pin(p, "middle")?;
        pin(p, "tip")?;
        for args in [
            &["bisect", "start", "HEAD", "base"][..],
            &["bisect", "reset"],
        ] {
            let out = invoke(p, reference, args)?;
            assert!(out.status.success(), "{args:?} {out:?}");
            assert_eq!(
                git(p, &["rev-parse", "HEAD:lib"])?.stdout,
                git(
                    p,
                    &[
                        "rev-parse",
                        if args[1] == "start" {
                            "main~1:lib"
                        } else {
                            "main:lib"
                        }
                    ]
                )?
                .stdout
            );
            assert_eq!(fs::read(p.join("lib/mapped"))?, b"tip\n");
        }
        Ok(())
    })
}

// upstream=t6134
#[test]
fn paths_inside_gitlinks_are_never_parent_files() -> Result {
    each(|p| {
        fs::write(p.join("lib/mapped"), b"dirty")?;
        let index = fs::read(p.join(".git/index"))?;
        for reference in [true, false] {
            let out = invoke(p, reference, &["add", "lib/mapped"])?;
            assert!(!out.status.success());
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                err.contains("lib/mapped") && err.contains("submodule"),
                "{err}"
            );
            assert_eq!(fs::read(p.join(".git/index"))?, index);
        }
        Ok(())
    })
}

// upstream=t6437
#[test]
fn merge_uses_child_ancestry_and_keeps_divergent_stages() -> Result {
    for divergent in [false, true] {
        compare(|p, reference| {
            pin(p, "second")?;
            git(p, &["checkout", "-b", "topic", "base"])?;
            if divergent {
                git(p, &["-C", "lib", "checkout", "--detach", "HEAD^"])?;
            }
            pin(p, "third")?;
            git(p, &["checkout", "main"])?;
            let result = invoke(p, reference, &["merge", "--no-edit", "topic"])?;
            assert_eq!(
                result.status.code(),
                Some(i32::from(divergent)),
                "{result:?}"
            );
            assert_eq!(
                git(p, &["ls-files", "-u"])?
                    .stdout
                    .split(|b| *b == b'\n')
                    .count()
                    - 1,
                if divergent { 3 } else { 0 }
            );
            Ok(())
        })?;
    }
    Ok(())
}

// upstream=t6438
#[test]
fn merge_replaces_a_clean_gitlink_but_preserves_dirty_child_files() -> Result {
    each(|p| {
        git(p, &["checkout", "-b", "file"])?;
        git(p, &["rm", "-f", "lib"])?;
        commit(p, "lib", "ordinary")?;
        git(p, &["checkout", "main"])?;
        git(p, &["-c", FILE, "submodule", "update", "--init"])?;
        let args = ["merge", "--ff-only", "file"];
        let local = p.join("lib/local");
        fs::write(&local, b"keep")?;
        assert!(!rgit(p, &args)?.status.success());
        assert_eq!(fs::read(&local)?, b"keep");
        fs::remove_file(local)?;
        let observe = || -> Result<_> {
            Ok([
                git(p, &["ls-files", "--stage"])?.stdout,
                git(p, &["rev-parse", "HEAD"])?.stdout,
                fs::read(p.join("lib"))?,
            ])
        };
        git(p, &args)?;
        let expected = observe()?;
        git(p, &["reset", "--hard", "base"])?;
        git(p, &["-c", FILE, "submodule", "update", "--init"])?;
        run(p, &args)?;
        assert_eq!(observe()?, expected);
        assert!(p.join(".git/modules/component/HEAD").is_file());
        Ok(())
    })
}

// upstream=t7402
#[test]
fn rebase_preserves_unrelated_gitlink_change() -> Result {
    compare(|p, reference| {
        git(p, &["checkout", "-b", "topic"])?;
        commit(p, "topic", "side")?;
        git(p, &["checkout", "main"])?;
        pin(p, "new tip")?;
        git(p, &["checkout", "topic"])?;
        let out = invoke(p, reference, &["rebase", "main"])?;
        assert!(out.status.success(), "{out:?}");
        Ok(())
    })
}

// upstream=t7403
#[test]
fn sync_skips_inactive_then_uses_branch_remote() -> Result {
    each(|p| {
        let child = p.join("lib");
        git(&child, &["remote", "rename", "origin", "mirror"])?;
        git(
            p,
            &[
                "config",
                "-f",
                ".gitmodules",
                "submodule.component.url",
                "../elsewhere",
            ],
        )?;
        git(p, &["config", "submodule.component.active", "false"])?;
        let before = fs::read(p.join(".git/config"))?;
        assert!(run(p, &["submodule", "sync"])?.stdout.is_empty());
        assert_eq!(fs::read(p.join(".git/config"))?, before);
        git(p, &["config", "submodule.component.active", "true"])?;
        let actual = run(p, &["submodule", "sync", "--recursive"])?;
        let url = git(&child, &["remote", "get-url", "mirror"])?.stdout;
        assert_eq!(
            actual.stdout,
            git(p, &["submodule", "sync", "--recursive"])?.stdout
        );
        assert_eq!(url, git(&child, &["remote", "get-url", "mirror"])?.stdout);
        assert_eq!(url, git(p, &["config", "submodule.component.url"])?.stdout);
        Ok(())
    })
}

// upstream=t7409
#[test]
fn separate_git_directory_keeps_child_worktree() -> Result {
    each(|p| {
        let root = p.parent().ok_or("fixture parent")?;
        git(
            root,
            &[
                "clone",
                "--separate-git-dir",
                "metadata",
                "parent",
                "separate",
            ],
        )?;
        let other = root.join("separate");
        git(&other, &["-c", FILE, "submodule", "update", "--init"])?;
        same(&other, &["submodule", "status"])?;
        same(&other, &["status", "--porcelain"])?;
        same(
            &other.join("lib"),
            &["rev-parse", "--show-superproject-working-tree"],
        )?;
        // Git for Windows writes a drive path with forward slashes, while
        // the separate parent gitdir was canonicalized to a verbatim path.
        let marker = other.join("lib/.git");
        let absolute = git(&other, &["-C", "lib", "rev-parse", "--absolute-git-dir"])?.stdout;
        fs::write(
            &marker,
            [b"gitdir: ".as_slice(), absolute.trim_ascii_end(), b"\r\n"].concat(),
        )?;
        same(&other, &["submodule", "status"])?;
        fs::write(&marker, b"gitdir: ../../metadata/modules-other/component\n")?;
        let refused = rgit(&other, &["submodule", "status"])?;
        assert_eq!(refused.status.code(), Some(128));
        assert!(String::from_utf8_lossy(&refused.stderr).contains("outside modules"));
        Ok(())
    })
}

fn embed(p: &Path) -> Result {
    git(p, &["submodule", "deinit", "--all"])?;
    fs::remove_dir_all(p.join(".git/modules/component"))?;
    git(p, &["clone", "../source", "lib"])?;
    git(p, &["submodule", "init"])?;
    Ok(())
}

// upstream=t7412
#[test]
fn absorb_preserves_child_and_deinit_does_not_recreate_it() -> Result {
    each(|p| {
        embed(p)?;
        fs::write(p.join("lib/local"), b"precious")?;
        let head = git(p, &["-C", "lib", "rev-parse", "HEAD"])?.stdout;
        for _ in 0..2 {
            run(p, &["submodule", "absorbgitdirs"])?;
        }
        assert!(p.join("lib/.git").is_file());
        assert!(p.join(".git/modules/component/HEAD").is_file());
        assert_eq!(head, git(p, &["-C", "lib", "rev-parse", "HEAD"])?.stdout);
        assert_eq!(fs::read(p.join("lib/local"))?, b"precious");
        same(p, &["status", "--porcelain=v2"])?;
        git(p, &["-C", "lib", "fsck", "--strict"])?;
        assert!(!rgit(p, &["submodule", "deinit", "--all"])?.status.success());
        run(p, &["submodule", "deinit", "--force", "--all"])?;
        same(p, &["submodule", "absorbgitdirs"])?;
        assert!(!p.join("lib/.git").exists());
        assert!(p.join(".git/modules/component/HEAD").is_file());
        Ok(())
    })
}

// upstream=t7413
#[test]
fn explicit_activity_overrides_includes_and_excludes() -> Result {
    each(|p| {
        git(p, &["config", "--unset", "submodule.component.active"])?;
        for pattern in ["l*", ":(exclude)lib"] {
            git(p, &["config", "--add", "submodule.active", pattern])?;
            same(p, &["submodule", "status"])?;
            same(p, &["grep", "--recurse-submodules", "needle"])?;
        }
        for flag in ["true", "false"] {
            git(p, &["config", "submodule.component.active", flag])?;
            same(p, &["submodule", "status"])?;
            #[cfg(unix)]
            same(p, &["submodule", "foreach", "--recursive", "echo $name"])?;
        }
        Ok(())
    })
}

// upstream=t7414
#[test]
fn embedded_repository_warns_only_on_first_add() -> Result {
    each(|p| {
        git(p, &["clone", "../source", "embedded"])?;
        for option in [false, true] {
            let args = if option {
                &["add", "--no-warn-embedded-repo", "embedded"][..]
            } else {
                &["add", "embedded"]
            };
            let expected = git(p, args)?;
            let stage = git(p, &["ls-files", "-s", "embedded"])?.stdout;
            git(p, &["rm", "--cached", "-f", "embedded"])?;
            let actual = run(p, args)?;
            for output in [expected, actual] {
                assert_eq!(
                    String::from_utf8_lossy(&output.stderr).contains("warning:"),
                    !option
                );
            }
            assert_eq!(stage, git(p, &["ls-files", "-s", "embedded"])?.stdout);
            git(p, &["rm", "--cached", "-f", "embedded"])?;
        }
        run(p, &["add", "embedded"])?;
        commit(&p.join("embedded"), "mapped", "advanced")?;
        assert!(run(p, &["add", "embedded"])?.stderr.is_empty());
        let head = git(p, &["-C", "embedded", "rev-parse", "HEAD"])?.stdout;
        assert_eq!(git(p, &["rev-parse", ":embedded"])?.stdout, head);
        Ok(())
    })
}

// upstream=t7416
#[test]
fn option_like_url_cannot_register() -> Result {
    each(|p| {
        git(p, &["submodule", "deinit", "--all"])?;
        git(
            p,
            &[
                "config",
                "-f",
                ".gitmodules",
                "submodule.component.url",
                "-invalid",
            ],
        )?;
        let before = fs::read(p.join(".git/config"))?;
        // Git may set active before diagnosing a missing URL. rgit
        // validates the complete file before publishing any registration.
        assert!(!rgit(p, &["submodule", "init"])?.status.success());
        assert_eq!(fs::read(p.join(".git/config"))?, before);
        assert!(
            !git_command(p)
                .args(["submodule", "init"])
                .output()?
                .status
                .success()
        );
        assert!(
            !git_command(p)
                .args(["config", "submodule.component.url"])
                .output()?
                .status
                .success()
        );
        Ok(())
    })
}

// upstream=t7417
#[test]
fn option_like_destination_does_not_stage_metadata() -> Result {
    each(|p| {
        let args = ["-c", FILE, "submodule", "add", "--", "../source", "-path"];
        let before = git(p, &["ls-files", "--stage"])?.stdout;
        let metadata = fs::read(p.join(".gitmodules"))?;
        for reference in [true, false] {
            assert!(!invoke(p, reference, &args)?.status.success());
            assert!(!p.join("-path").exists());
            assert_eq!(before, git(p, &["ls-files", "--stage"])?.stdout);
            assert_eq!(metadata, fs::read(p.join(".gitmodules"))?);
        }
        Ok(())
    })
}

// upstream=t7418
#[test]
fn sparse_metadata_is_read_from_index_without_materializing_it() -> Result {
    each(|p| {
        git(p, &["submodule", "deinit", "--all"])?;
        git(p, &["update-index", "--skip-worktree", ".gitmodules"])?;
        fs::remove_file(p.join(".gitmodules"))?;
        git(p, &["submodule", "init"])?;
        let expected = git(p, &["config", "submodule.component.url"])?.stdout;
        git(p, &["config", "--remove-section", "submodule.component"])?;
        run(p, &["submodule", "init"])?;
        assert_eq!(
            git(p, &["config", "submodule.component.url"])?.stdout,
            expected
        );
        run(p, &["-c", FILE, "submodule", "update"])?;
        assert_eq!(fs::read(p.join("lib/mapped"))?, b"needle one\n");
        assert!(!p.join(".gitmodules").exists());
        Ok(())
    })
}

// upstream=t7420
#[test]
fn url_and_branch_edits_use_module_name_without_staging() -> Result {
    each(|p| {
        let metadata = p.join(".gitmodules");
        let mut contents = fs::read(&metadata)?;
        contents.extend_from_slice(b"# retained\n");
        fs::write(&metadata, &contents)?;
        let index = git(p, &["ls-files", "--stage"])?.stdout;
        for args in [
            &["submodule", "set-url", "lib", "../next source"][..],
            &["submodule", "set-branch", "-b", "stable", "lib"],
            &["submodule", "set-branch", "--default", "lib"],
        ] {
            let original = fs::read(&metadata)?;
            let config = p.join(".git/config");
            let nested = p.join(".git/modules/component/config");
            let (a, b) = (fs::read(&config)?, fs::read(&nested)?);
            let expected = git(p, args)?;
            let observe = || -> Result<_> {
                Ok([
                    fs::read(&metadata)?,
                    git(p, &["config", "submodule.component.url"])?.stdout,
                    git(p, &["-C", "lib", "remote", "get-url", "origin"])?.stdout,
                ])
            };
            let after = observe()?;
            fs::write(&metadata, original)?;
            fs::write(&config, a)?;
            fs::write(&nested, b)?;
            assert_eq!(run(p, args)?.stdout, expected.stdout);
            assert_eq!(observe()?, after);
            assert_eq!(git(p, &["ls-files", "--stage"])?.stdout, index);
        }
        Ok(())
    })
}

// upstream=t7425
#[test]
fn extension_registers_conventional_gitdir_and_refuses_redirect() -> Result {
    each(|p| {
        git(p, &["submodule", "deinit", "--all"])?;
        git(p, &["config", "core.repositoryformatversion", "1"])?;
        git(p, &["config", "extensions.submodulePathConfig", "true"])?;
        let key = "submodule.component.gitdir";
        // Git versions predating this repository extension cannot open
        // the fixture. Still exercise rgit and inspect the config directly.
        let supports = git_command(p)
            .args(["rev-parse", "--git-dir"])
            .output()?
            .status
            .success();
        let root = p.parent().ok_or("fixture parent")?;
        run(p, &["submodule", "init"])?;
        assert_eq!(
            git(root, &["config", "-f", "parent/.git/config", key])?.stdout,
            b".git/modules/component\n"
        );
        run(p, &["-c", FILE, "submodule", "update"])?;
        if supports {
            same(p, &["submodule", "status"])?;
        } else {
            eprintln!("SKIP C Git lacks extensions.submodulePathConfig");
            run(p, &["submodule", "status"])?;
        }
        git(
            root,
            &["config", "-f", "parent/.git/config", key, "../source/.git"],
        )?;
        let before = fs::read(p.join(".git/config"))?;
        assert!(!rgit(p, &["submodule", "sync"])?.status.success());
        assert_eq!(fs::read(p.join(".git/config"))?, before);
        Ok(())
    })
}

// upstream=t7426
#[test]
fn default_remote_uses_single_renamed_remote() -> Result {
    each(|p| {
        git(p, &["-C", "lib", "remote", "rename", "origin", "mirror"])?;
        let args = ["submodule--helper", "get-default-remote", "lib"];
        let actual = run(p, &args)?;
        assert_eq!(actual.stdout, b"mirror\n");
        let expected = git_command(p).args(args).output()?;
        if expected.status.success() {
            assert_eq!(actual.stdout, expected.stdout);
        } else {
            let message = String::from_utf8_lossy(&expected.stderr);
            assert!(message.contains("unknown subcommand"), "{message}");
            eprintln!("SKIP older Git lacks get-default-remote");
        }
        assert!(
            !rgit(p, &["submodule--helper", "get-default-remote", "outer"])?
                .status
                .success()
        );
        Ok(())
    })
}

// upstream=t7506
#[test]
fn dirty_status_diff_and_summary_compare_distinct_endpoints() -> Result {
    each(|p| {
        pin(p, "needle two")?;
        commit(&p.join("lib"), "mapped", "needle three")?;
        fs::write(p.join("lib/mapped"), "local\n")?;
        fs::write(p.join("lib/untracked"), "untracked\n")?;
        for args in [
            &["status", "--short"][..],
            &["status", "--porcelain"],
            &["status", "--porcelain=v2"],
            &["diff", "--submodule=log"],
            &["diff", "--submodule=diff"],
            &["submodule", "summary"],
            &["submodule", "summary", "--files"],
            &["submodule", "summary", "--cached", "base"],
            &["submodule", "summary", "-n", "1", "base", "--", "lib"],
        ] {
            same(p, args)?;
        }
        git(p, &["-C", "lib", "checkout", "-f", "HEAD~2"])?;
        same(p, &["submodule", "summary"])?;
        Ok(())
    })
}

// upstream=t7814
#[test]
fn grep_tracks_each_source_and_uses_superproject_pathspecs() -> Result {
    each(|p| {
        pin(p, "needle two")?;
        fs::write(p.join("lib/mapped"), "needle staged\n")?;
        git(p, &["-C", "lib", "add", "mapped"])?;
        fs::write(p.join("lib/mapped"), "needle modified\n")?;
        for args in [
            &["grep", "--recurse-submodules", "-n", "needle"][..],
            &["grep", "-e", "needle", "--recurse-submodules", "--cached"],
            &[
                "grep",
                "-e",
                "needle",
                "--recurse-submodules",
                "HEAD",
                "HEAD^",
            ],
            &[
                "grep",
                "-E",
                "--recurse-submodules",
                "needle (one|two)",
                "HEAD",
                "--",
                "lib/*",
            ],
            &[
                "grep",
                "-F",
                "--recurse-submodules",
                "needle",
                "--",
                "lib/mapped",
            ],
            &[
                "grep",
                "-c",
                "--recurse-submodules",
                "needle",
                "--",
                "*.missing",
            ],
            &[
                "grep",
                "-l",
                "--recurse-submodules",
                "needle",
                "--",
                ":(exclude)lib",
            ],
            &["grep", "--untracked", "--recurse-submodules", "needle"],
        ] {
            same(p, args)?;
        }
        same(
            p,
            &[
                "-c",
                "submodule.recurse=true",
                "-c",
                "grep.patternType=extended",
                "grep",
                "needle (modified|outside)",
            ],
        )?;
        git(p, &["config", "submodule.recurse", "true"])?;
        same(p, &["grep", "needle"])?;
        same(p, &["grep", "--no-recurse-submodules", "needle"])?;
        Ok(())
    })
}

#[cfg(debug_assertions)]
#[test]
fn interrupted_absorption_retries_and_metadata_lock_is_respected() -> Result {
    each(|p| {
        embed(p)?;
        let head = git(p, &["-C", "lib", "rev-parse", "HEAD"])?.stdout;
        let child_lock = p.join("lib/.git/config.lock");
        fs::write(&child_lock, b"other")?;
        assert!(!rgit(p, &["submodule", "absorbgitdirs"])?.status.success());
        assert_eq!(fs::read(&child_lock)?, b"other");
        fs::remove_file(child_lock)?;
        for phase in ["before-move", "after-move", "published"] {
            let out = Command::new(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(p)
                .env("GIT_CONFIG_GLOBAL", p.join("no-global"))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("RGIT_FAILPOINT", format!("submodule.absorb-{phase}:error"))
                .args(["submodule", "absorbgitdirs"])
                .output()?;
            crate::lifecycle_support::crash::expect_injected(
                &out,
                &format!("submodule.absorb-{phase}"),
            )?;
            assert_eq!(p.join("lib/.git").is_file(), phase == "published");
            assert!(!p.join("lib/.git.lock").exists());
            assert_eq!(git(p, &["-C", "lib", "rev-parse", "HEAD"])?.stdout, head);
        }
        run(p, &["submodule", "absorbgitdirs"])?;
        let original = fs::read(p.join(".gitmodules"))?;
        let lock = p.join(".gitmodules.lock");
        fs::write(&lock, b"other")?;
        assert!(
            !rgit(p, &["submodule", "set-url", "lib", "../changed"])?
                .status
                .success()
        );
        assert_eq!(fs::read(lock)?, b"other");
        assert_eq!(fs::read(p.join(".gitmodules"))?, original);
        Ok(())
    })
}

#[cfg(debug_assertions)]
#[test]
fn absorption_preserves_config_changed_during_move() -> Result {
    use crate::lifecycle_support::crash::Paused;
    each(|p| {
        embed(p)?;
        let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
        command
            .arg("-C")
            .arg(p)
            .env("GIT_CONFIG_GLOBAL", p.join("no-global"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["submodule", "absorbgitdirs"]);
        let paused = Paused::spawn(&mut command, "submodule.absorb-after-move")?;
        let moved = p.join(".git/modules/component");
        assert!(!moved.join("config.lock").exists());
        let mut changed = fs::read(moved.join("config"))?;
        changed.extend_from_slice(b"\n# concurrent change\n");
        fs::write(moved.join("config"), &changed)?;
        let out = paused.release()?;
        assert_eq!(out.status.code(), Some(128), "{out:?}");
        assert_eq!(fs::read(p.join("lib/.git/config"))?, changed);
        assert!(!moved.exists());
        assert!(!p.join("lib/.git.lock").exists());
        run(p, &["submodule", "absorbgitdirs"])?;
        assert!(fs::read(moved.join("config"))?.starts_with(&changed));
        Ok(())
    })
}

#[cfg(target_os = "macos")]
#[test]
fn absorption_preserves_live_and_final_unmap_child_writes() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for phase in ["live", "final-unmap"] {
        each(|p| {
            embed(p)?;
            let out = Command::new("python3")
                .arg(&helper)
                .arg(p.join("lib"))
                .arg(phase)
                .arg("::command::")
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(p)
                .args(["submodule", "absorbgitdirs"])
                .output()?;
            let log = String::from_utf8(out.stdout)?;
            if log.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                eprintln!("{log}");
                return Ok(());
            }
            assert!(
                out.status.success()
                    && log.contains("STATUS PASS APFS")
                    && log.contains("RESULT 0 "),
                "{log}"
            );
            assert!(p.join("lib/.git").is_file());
            assert_eq!(
                fs::read(p.join("lib/mapped"))?,
                b"needle one\n".iter().map(|b| b ^ 1).collect::<Vec<_>>()
            );
            Ok(())
        })?;
    }
    Ok(())
}

// Recursive transfers use the configured remote on each child.
#[test]
fn renamed_remote_supports_fetch_update_and_on_demand_push() -> Result {
    compare(|p, reference| {
        let root = p.parent().ok_or("fixture parent")?;
        let source = root.join("source");
        let child = p.join("lib");
        git(&child, &["remote", "rename", "origin", "mirror"])?;
        git(root, &["clone", "--bare", "parent", "receiver"])?;
        git(p, &["remote", "add", "mirror", "../receiver"])?;
        commit(&source, "mapped", "new upstream")?;
        let transfer = |args: &[&str]| -> Result {
            let out = invoke(p, reference, &[&["-c", FILE][..], args].concat())?;
            assert!(out.status.success(), "{args:?} {out:?}");
            Ok(())
        };
        transfer(&["fetch", "--recurse-submodules", "mirror"])?;
        let tip = git(&source, &["rev-parse", "HEAD"])?.stdout;
        assert_eq!(git(&child, &["rev-parse", "mirror/main"])?.stdout, tip);
        assert_eq!(fs::read(child.join("mapped"))?, b"needle one\n");
        transfer(&["submodule", "update", "--remote", "lib"])?;
        assert_eq!(git(&child, &["rev-parse", "HEAD"])?.stdout, tip);
        git(&child, &["checkout", "main"])?;
        git(&child, &["merge", "--ff-only", "mirror/main"])?;
        git(&source, &["checkout", "--detach"])?;
        pin(p, "publish")?;
        transfer(&["push", "--recurse-submodules=on-demand", "mirror", "main"])?;
        assert_eq!(
            git(&source, &["rev-parse", "main"])?.stdout,
            git(p, &["rev-parse", "HEAD:lib"])?.stdout
        );
        assert_eq!(
            git(&root.join("receiver"), &["rev-parse", "main"])?.stdout,
            git(p, &["rev-parse", "HEAD"])?.stdout
        );
        Ok(())
    })
}
