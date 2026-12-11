//! PWR-458: differential submodule lifecycle and inspection parity against
//! black-box C Git across SHA-1/SHA-256 and files/reftable repositories.
//!
//! C Git builds every fixture and is the comparison oracle. rgit never
//! invokes C Git; `foreach` commands here run only `echo`, `pwd` and `false`.

#[allow(unused_imports)]
use crate::support;

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use support::Result;

const FORMATS: [(&str, &str); 4] = [
    ("sha1", "files"),
    ("sha1", "reftable"),
    ("sha256", "files"),
    ("sha256", "reftable"),
];

/// One isolated fixture tree with a shared operator configuration that
/// permits local `file` transports for submodules, as C Git requires.
struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    global: PathBuf,
    hash: &'static str,
    refs: &'static str,
}

impl Fixture {
    fn new(hash: &'static str, refs: &'static str) -> Result<Option<Self>> {
        let tmp = tempfile::tempdir()?;
        let root = dunce::canonicalize(tmp.path())?;
        let global = root.join("operator.gitconfig");
        fs::write(&global, "[protocol \"file\"]\n\tallow = always\n")?;
        let fixture = Self {
            _tmp: tmp,
            root,
            global,
            hash,
            refs,
        };
        let probe = fixture.root.join("probe");
        let output = fixture.git_output(&fixture.root, &fixture.init_args(&probe))?;
        if !output.status.success() {
            if refs == "reftable" && std::env::var_os("CI").is_none() {
                eprintln!("SKIP {hash}/{refs}: C Git lacks reftable");
                return Ok(None);
            }
            return Err(format!("git init: {output:?}").into());
        }
        Ok(Some(fixture))
    }

    fn init_args(&self, path: &Path) -> Vec<String> {
        vec![
            "init".into(),
            "-q".into(),
            "-b".into(),
            "main".into(),
            format!("--object-format={}", self.hash),
            format!("--ref-format={}", self.refs),
            path.display().to_string(),
        ]
    }

    fn env(&self, command: &mut Command) {
        command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &self.global)
            .env("HOME", &self.root)
            .env("XDG_CONFIG_HOME", self.root.join("xdg"))
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_ALLOW_PROTOCOL")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_OBJECT_DIRECTORY");
    }

    fn git_output<S: AsRef<std::ffi::OsStr>>(&self, dir: &Path, args: &[S]) -> Result<Output> {
        let mut command = Command::new("git");
        command.current_dir(dir).args(args);
        self.env(&mut command);
        Ok(command.output()?)
    }

    fn git(&self, dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
        let output = self.git_output(dir, args)?;
        assert!(
            output.status.success(),
            "git {args:?} in {dir:?}: {output:?}"
        );
        Ok(output.stdout)
    }

    fn text(&self, dir: &Path, args: &[&str]) -> Result<String> {
        Ok(String::from_utf8(self.git(dir, args)?)?.trim().to_owned())
    }

    fn rgit(&self, dir: &Path, args: &[&str]) -> Result<Output> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
        command.arg("-C").arg(dir).args(args).current_dir(dir);
        self.env(&mut command);
        Ok(command.output()?)
    }

    fn rgit_ok(&self, dir: &Path, args: &[&str]) -> Result<Output> {
        let output = self.rgit(dir, args)?;
        assert!(
            output.status.success(),
            "rgit {args:?} in {dir:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output)
    }

    /// Compare exit status and stdout with C Git.
    fn same(&self, dir: &Path, args: &[&str]) -> Result {
        let expected = self.git_output(dir, args)?;
        let actual = self.rgit(dir, args)?;
        let label = format!("{}/{} {args:?} in {dir:?}", self.hash, self.refs);
        assert_eq!(
            actual.status.code(),
            expected.status.code(),
            "{label}: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&actual.stdout),
            String::from_utf8_lossy(&expected.stdout),
            "{label}"
        );
        Ok(())
    }

    fn repo(&self, name: &str) -> Result<PathBuf> {
        let path = self.root.join(name);
        self.git(
            &self.root,
            &self
                .init_args(&path)
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        )?;
        Ok(path)
    }

    fn commit(&self, dir: &Path, file: &str, data: &str, message: &str) -> Result<String> {
        let path = dir.join(file);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, data)?;
        self.git(dir, &["add", file])?;
        self.git(dir, &["commit", "-q", "-m", message])?;
        self.text(dir, &["rev-parse", "HEAD"])
    }

    /// child (three commits) recorded at its second commit in `sup/sub`.
    fn superproject(&self) -> Result<(PathBuf, PathBuf)> {
        let child = self.repo("child")?;
        self.commit(&child, "f", "one\n", "child one")?;
        self.commit(&child, "f", "one\ntwo\n", "child two")?;
        self.commit(&child, "f", "one\ntwo\nthree\n", "child three")?;
        let sup = self.repo("sup")?;
        self.commit(&sup, "s", "s\n", "sup")?;
        self.git(&sup, &["submodule", "add", "-q", "../child", "sub"])?;
        self.git(&sup.join("sub"), &["checkout", "-q", "HEAD~1"])?;
        self.git(&sup, &["add", "sub"])?;
        self.git(&sup, &["commit", "-q", "-m", "add sub"])?;
        Ok((child, sup))
    }

    /// top/d/mid/leaf: two levels of nesting.
    fn nested(&self) -> Result<PathBuf> {
        let child = self.repo("child")?;
        self.commit(&child, "f", "one\n", "child one")?;
        self.commit(&child, "f", "one\ntwo\n", "child two")?;
        let mid = self.repo("mid")?;
        self.commit(&mid, "m", "m\n", "mid")?;
        self.git(&mid, &["submodule", "add", "-q", "../child", "leaf"])?;
        self.git(&mid, &["commit", "-q", "-m", "leaf"])?;
        let top = self.repo("top")?;
        self.commit(&top, "t", "t\n", "top")?;
        self.git(&top, &["submodule", "add", "-q", "../mid", "d/mid"])?;
        self.git(&top, &["commit", "-q", "-m", "mid"])?;
        Ok(top)
    }
}

fn each(mut test: impl FnMut(&Fixture) -> Result) -> Result {
    for (hash, refs) in FORMATS {
        if let Some(fixture) = Fixture::new(hash, refs)? {
            test(&fixture)?;
        }
    }
    Ok(())
}

const INSPECT: &[&[&str]] = &[
    &["status", "--short"],
    &["status", "--porcelain"],
    &["status", "--porcelain=v2"],
    &["status", "--short", "--ignore-submodules=none"],
    &["status", "--short", "--ignore-submodules=untracked"],
    &["status", "--short", "--ignore-submodules=dirty"],
    &["status", "--short", "--ignore-submodules=all"],
    &["status", "--porcelain=v2", "--ignore-submodules=untracked"],
    &["diff"],
    &["diff", "--ignore-submodules=none"],
    &["diff", "--ignore-submodules=all"],
    &["diff", "--stat"],
    &["diff", "--raw"],
    &["diff", "--name-status"],
    &["diff", "--submodule=short"],
    &["diff", "--submodule=log"],
    &["diff", "--submodule=log", "--ignore-submodules=none"],
    &["diff", "--submodule=diff"],
    &["diff", "--cached"],
    &["diff", "--cached", "--submodule=log"],
    &["diff", "--cached", "--submodule=diff"],
    &["diff", "--cached", "--ignore-submodules=all"],
    &["diff", "HEAD", "--submodule=log"],
    &["submodule", "status"],
    &["submodule", "status", "--cached"],
    &["submodule"],
];

fn inspect(fixture: &Fixture, sup: &Path) -> Result {
    for args in INSPECT {
        fixture.same(sup, args)?;
    }
    Ok(())
}

#[test]
fn gitlink_status_and_diff_states_match_git() -> Result {
    each(|fx| {
        let (child, sup) = fx.superproject()?;
        let sub = sup.join("sub");
        inspect(fx, &sup)?;
        // Untracked content only.
        fs::write(sub.join("untracked"), "u\n")?;
        inspect(fx, &sup)?;
        // Modified tracked content as well.
        fs::write(sub.join("f"), "one\ntwo\ndirty\n")?;
        inspect(fx, &sup)?;
        // New commits, still dirty.
        fx.git(&sub, &["checkout", "-q", "-f", "main"])?;
        fs::write(sub.join("f"), "one\ntwo\nthree\ndirty\n")?;
        inspect(fx, &sup)?;
        // New commits, clean.
        fx.git(&sub, &["checkout", "-q", "f"])?;
        fs::remove_file(sub.join("untracked"))?;
        inspect(fx, &sup)?;
        // Staged gitlink, then a rewind behind the staged commit.
        fx.git(&sup, &["add", "sub"])?;
        inspect(fx, &sup)?;
        fx.git(&sub, &["checkout", "-q", "HEAD~2"])?;
        inspect(fx, &sup)?;
        // Divergent history inside the module.
        fx.git(&sub, &["checkout", "-q", "-b", "side"])?;
        fx.commit(&sub, "d", "d\n", "side one")?;
        inspect(fx, &sup)?;
        // A recorded commit the module does not have.
        let missing = fx
            .text(&child, &["rev-parse", "HEAD"])?
            .replace(|c: char| c != '0', "1");
        let missing = format!("160000,{missing},sub");
        fx.git(&sup, &["update-index", "--cacheinfo", &missing])?;
        fx.same(&sup, &["diff", "--cached", "--submodule=log"])?;
        fx.same(&sup, &["diff", "--submodule=log"])?;
        fx.git(&sup, &["reset", "-q"])?;
        // Configured ignore settings.
        fs::write(sub.join("untracked"), "u\n")?;
        fx.git(&sup, &["config", "submodule.sub.ignore", "untracked"])?;
        fx.same(&sup, &["status", "--short"])?;
        fx.git(&sup, &["config", "submodule.sub.ignore", "all"])?;
        fx.same(&sup, &["status", "--porcelain=v2"])?;
        fx.same(&sup, &["status", "--short", "--ignore-submodules=none"])?;
        fx.git(&sup, &["config", "--unset", "submodule.sub.ignore"])?;
        fx.git(
            &sup,
            &[
                "config",
                "-f",
                ".gitmodules",
                "submodule.sub.ignore",
                "dirty",
            ],
        )?;
        fx.same(&sup, &["status", "--short"])?;
        fx.git(&sup, &["config", "diff.submodule", "log"])?;
        fx.same(&sup, &["diff"])?;
        // A deleted checkout is a worktree deletion.
        fx.git(&sup, &["checkout", "-q", ".gitmodules"])?;
        fs::remove_dir_all(&sub)?;
        inspect(fx, &sup)?;
        Ok(())
    })
}

#[test]
fn history_patches_render_gitlinks_like_git() -> Result {
    each(|fx| {
        let (_, sup) = fx.superproject()?;
        for args in [
            &["diff", "HEAD~2", "HEAD"][..],
            &["diff", "HEAD~1", "HEAD"],
            &["diff", "HEAD~1", "HEAD", "--submodule=log"],
            &["diff", "HEAD~1", "HEAD", "--stat"],
            &["diff", "HEAD~1", "HEAD", "--raw"],
            &["diff", "HEAD~1", "HEAD", "--submodule=diff"],
            &["diff", "HEAD", "HEAD~1", "--submodule=log"],
            &["diff", "HEAD", "HEAD~1", "--submodule=diff"],
        ] {
            fx.same(&sup, args)?;
        }
        Ok(())
    })
}

#[test]
fn nested_modules_clone_recursively_with_git_layout() -> Result {
    each(|fx| {
        let top = fx.nested()?;
        let expected = fx.root.join("expected");
        let actual = fx.root.join("actual");
        let refs = format!("--ref-format={}", fx.refs);
        fx.git(
            &fx.root,
            &[
                "clone",
                "-q",
                &refs,
                "--recurse-submodules",
                "top",
                "expected",
            ],
        )?;
        let cloned = fx.rgit_ok(&fx.root, &["clone", &refs, "--recursive", "top", "actual"])?;
        assert!(
            String::from_utf8(cloned.stdout)?.contains("Submodule path 'd/mid/leaf': checked out"),
            "{}/{}",
            fx.hash,
            fx.refs
        );
        let _ = top;
        for checkout in [&expected, &actual] {
            fx.git(checkout, &["fsck", "--strict"])?;
            fx.git(&checkout.join("d/mid"), &["fsck", "--strict"])?;
            fx.git(&checkout.join("d/mid/leaf"), &["fsck", "--strict"])?;
        }
        let probe = |dir: &Path| -> Result<Vec<String>> {
            Ok(vec![
                fx.text(dir, &["submodule", "status", "--recursive"])?,
                fx.text(dir, &["status", "--porcelain=v2"])?,
                fx.text(dir, &["config", "--get-all", "submodule.active"])?,
                fs::read_to_string(dir.join("d/mid/.git"))?,
                fs::read_to_string(dir.join("d/mid/leaf/.git"))?,
                fx.text(
                    dir,
                    &["config", "-f", ".git/modules/d/mid/config", "core.worktree"],
                )?,
                fx.text(
                    dir,
                    &[
                        "config",
                        "-f",
                        ".git/modules/d/mid/modules/leaf/config",
                        "core.worktree",
                    ],
                )?,
                fx.text(
                    &dir.join("d/mid/leaf"),
                    &["rev-parse", "--show-object-format"],
                )?,
                fx.text(&dir.join("d/mid"), &["rev-parse", "--show-ref-format"])?,
                fx.text(&dir.join("d/mid"), &["status", "--porcelain=v2"])?,
            ])
        };
        assert_eq!(
            probe(&actual)?,
            probe(&expected)?,
            "{}/{}",
            fx.hash,
            fx.refs
        );
        for args in [
            &["submodule", "status", "--recursive"][..],
            &["submodule", "status", "--recursive", "--cached"],
            &["submodule", "status", "d/mid"],
            &["submodule", "status", "nope"],
        ] {
            fx.same(&expected, args)?;
        }
        fs::write(expected.join("d/mid/leaf/f"), "changed\n")?;
        for args in [
            &["status", "--porcelain=v2"][..],
            &["status", "--short"],
            &["diff", "--submodule=diff"],
            &["diff", "--submodule=log"],
        ] {
            fx.same(&expected, args)?;
        }
        Ok(())
    })
}

#[cfg(unix)]
#[test]
fn foreach_matches_git_environment_order_and_failures() -> Result {
    each(|fx| {
        let top = fx.nested()?;
        let clone = fx.root.join("clone");
        fx.git(
            &fx.root,
            &["clone", "-q", "--recurse-submodules", "top", "clone"],
        )?;
        let _ = top;
        let script = "echo \"$name|$sm_path|$displaypath|$sha1|$toplevel|$GIT_DIR\"; pwd";
        for dir in [clone.clone(), clone.join("d")] {
            for args in [
                &["submodule", "foreach", script][..],
                &["submodule", "foreach", "--recursive", script],
                &[
                    "submodule",
                    "--quiet",
                    "foreach",
                    "--recursive",
                    "echo $displaypath",
                ],
                &["submodule", "foreach", "echo", "literal", "$name"],
                &["submodule", "foreach", "false"],
                &["submodule", "foreach", "--recursive", "test $name != leaf"],
            ] {
                fx.same(&dir, args)?;
            }
        }
        let failed = fx.rgit(&clone, &["submodule", "foreach", "false"])?;
        assert_eq!(
            String::from_utf8_lossy(&failed.stderr),
            "fatal: run_command returned non-zero status for d/mid\n.\n"
        );
        Ok(())
    })
}

#[test]
fn init_update_strategies_and_deinit_match_git() -> Result {
    each(|fx| {
        let (child, _) = fx.superproject()?;
        let main = fx.text(&child, &["rev-parse", "main"])?;
        let second = fx.text(&child, &["rev-parse", "main~1"])?;
        for (tool, name) in [(false, "with-git"), (true, "with-rgit")] {
            let dir = fx.root.join(name);
            fx.git(&fx.root, &["clone", "-q", "sup", name])?;
            let run = |args: &[&str]| -> Result<Output> {
                if tool {
                    fx.rgit(&dir, args)
                } else {
                    fx.git_output(&dir, args)
                }
            };
            let init = run(&["submodule", "init"])?;
            assert!(init.status.success(), "{init:?}");
            let registered = fx.text(&dir, &["config", "--get-regexp", "^submodule\\."])?;
            let update = run(&["submodule", "update"])?;
            assert!(update.status.success(), "{update:?}");
            let checked = String::from_utf8(update.stdout)?;
            let again = run(&["submodule", "update"])?;
            assert!(again.stdout.is_empty(), "{again:?}");
            let sub = dir.join("sub");
            fx.git(&sub, &["checkout", "-q", "-b", "work"])?;
            fx.commit(&sub, "w", "w\n", "work")?;
            let cacheinfo = format!("160000,{main},sub");
            fx.git(&dir, &["update-index", "--cacheinfo", &cacheinfo])?;
            let merged = run(&["submodule", "update", "--merge"])?;
            assert!(merged.status.success(), "{merged:?}");
            let merge_state = (
                fx.text(&sub, &["rev-parse", "--abbrev-ref", "HEAD"])?,
                fx.text(&sub, &["log", "-1", "--format=%s%n%P"])?
                    .lines()
                    .count(),
                fx.text(&sub, &["log", "-1", "--format=%s"])?,
                fx.text(&sub, &["rev-parse", "HEAD^2"])?,
            );
            fx.git(&sub, &["reset", "-q", "--hard", "HEAD~1"])?;
            let rebased = run(&["submodule", "update", "--rebase"])?;
            assert!(rebased.status.success(), "{rebased:?}");
            let rebase_state = (
                fx.text(&sub, &["rev-parse", "--abbrev-ref", "HEAD"])?,
                fx.text(&sub, &["rev-parse", "HEAD~1"])?,
                fx.text(&sub, &["log", "-1", "--format=%s"])?,
            );
            let cacheinfo = format!("160000,{second},sub");
            fx.git(&dir, &["update-index", "--cacheinfo", &cacheinfo])?;
            let checkout = run(&["submodule", "update", "--checkout"])?;
            assert!(checkout.status.success(), "{checkout:?}");
            let checkout_state = (
                String::from_utf8(checkout.stdout)?,
                fx.text(&sub, &["rev-parse", "HEAD"])?,
                fx.git_output(&sub, &["symbolic-ref", "-q", "HEAD"])?
                    .status
                    .code(),
            );
            fx.git(&dir, &["config", "submodule.sub.update", "none"])?;
            fx.git(
                &dir,
                &["update-index", "--cacheinfo", &format!("160000,{main},sub")],
            )?;
            let skipped = run(&["submodule", "update"])?;
            assert!(
                skipped.stdout.is_empty() && skipped.status.success(),
                "{skipped:?}"
            );
            fx.git(&dir, &["config", "--unset", "submodule.sub.update"])?;
            let deinit = run(&["submodule", "deinit", "-f", "sub"])?;
            assert!(deinit.status.success(), "{deinit:?}");
            let cleared = (
                fs::read_dir(&sub)?.count(),
                fx.git_output(&dir, &["config", "--get-regexp", "^submodule\\."])?
                    .stdout,
                dir.join(".git/modules/sub/HEAD").exists(),
            );
            let reinit = run(&["submodule", "update", "--init"])?;
            assert!(reinit.status.success(), "{reinit:?}");
            fx.git(&sub, &["fsck", "--strict"])?;
            let state = (
                registered,
                checked,
                merge_state,
                rebase_state,
                checkout_state,
                cleared,
                fx.text(&dir, &["submodule", "status"])?,
            );
            if tool {
                let expected = fs::read_to_string(fx.root.join("expected-state"))?;
                assert_eq!(format!("{state:?}"), expected, "{}/{}", fx.hash, fx.refs);
            } else {
                fs::write(fx.root.join("expected-state"), format!("{state:?}"))?;
            }
        }
        Ok(())
    })
}

#[test]
fn add_with_depth_name_and_branch_matches_git() -> Result {
    each(|fx| {
        let (child, _) = fx.superproject()?;
        let url = if cfg!(windows) {
            format!("file:///{}", child.display().to_string().replace('\\', "/"))
        } else {
            format!("file://{}", child.display())
        };
        let mut states = Vec::new();
        for (tool, name) in [(false, "add-git"), (true, "add-rgit")] {
            let dir = fx.repo(name)?;
            fx.commit(&dir, "x", "x\n", "base")?;
            let args = [
                "submodule",
                "add",
                "--depth",
                "1",
                "-b",
                "main",
                "--name",
                "lib",
                &url,
                "deps/lib",
            ];
            let output = if tool {
                fx.rgit(&dir, &args)?
            } else {
                fx.git_output(&dir, &args)?
            };
            assert!(output.status.success(), "{output:?}");
            fx.git(&dir.join("deps/lib"), &["fsck"])?;
            states.push((
                fs::read_to_string(dir.join(".gitmodules"))?,
                fx.text(&dir, &["config", "--get-regexp", "^submodule\\."])?,
                fx.text(&dir, &["diff", "--cached", "--name-status"])?,
                fx.text(&dir.join("deps/lib"), &["rev-list", "--count", "HEAD"])?,
                fs::read_to_string(dir.join("deps/lib/.git"))?,
                fx.text(
                    &dir,
                    &["config", "-f", ".git/modules/lib/config", "core.worktree"],
                )?,
                fx.text(&dir, &["submodule", "status"])?,
            ));
        }
        assert_eq!(states[1], states[0], "{}/{}", fx.hash, fx.refs);
        Ok(())
    })
}

#[test]
fn submodule_transports_follow_git_protocol_policy() -> Result {
    let Some(fx) = Fixture::new("sha1", "files")? else {
        return Ok(());
    };
    let child = fx.repo("child")?;
    fx.commit(&child, "f", "one\n", "one")?;
    fs::write(&fx.global, "")?;
    let cases: [(&[&str], Option<&str>, bool); 6] = [
        (&[], None, false),
        (&["-c", "protocol.file.allow=always"], None, true),
        (&["-c", "protocol.allow=always"], None, true),
        (&["-c", "protocol.file.allow=never"], None, false),
        (&["-c", "protocol.file.allow=user"], None, false),
        (&[], Some("file"), true),
    ];
    for (index, (config, allow, permitted)) in cases.into_iter().enumerate() {
        for tool in [false, true] {
            let dir = fx.repo(&format!("p{index}-{tool}"))?;
            fx.commit(&dir, "x", "x\n", "base")?;
            let args = [config, &["submodule", "add", "../child", "sub"]].concat();
            let mut command = if tool {
                let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
                command.arg("-C").arg(&dir);
                command
            } else {
                Command::new("git")
            };
            command.current_dir(&dir).args(&args);
            fx.env(&mut command);
            if let Some(allow) = allow {
                command.env("GIT_ALLOW_PROTOCOL", allow);
            }
            let output = command.output()?;
            assert_eq!(
                output.status.success(),
                permitted,
                "{tool} {args:?}: {output:?}"
            );
            if !permitted {
                assert!(!dir.join(".git/modules/sub").exists(), "{args:?}");
                assert!(!dir.join(".gitmodules").exists(), "{args:?}");
            }
        }
    }
    Ok(())
}

#[test]
fn hostile_gitmodules_are_refused_before_any_write() -> Result {
    each(|fx| {
        let (_, sup) = fx.superproject()?;
        let id = fx.text(&sup, &["rev-parse", "HEAD:sub"])?;
        let cases: &[(&str, &str)] = &[
            (
                "traversal-name",
                "[submodule \"../../hooks\"]\n\tpath = sub\n\turl = ../child\n",
            ),
            (
                "dash-name",
                "[submodule \"-x\"]\n\tpath = sub\n\turl = ../child\n",
            ),
            (
                "git-name",
                "[submodule \"a/.git\"]\n\tpath = sub\n\turl = ../child\n",
            ),
            (
                "traversal-path",
                "[submodule \"sub\"]\n\tpath = ../sub\n\turl = ../child\n",
            ),
            (
                "dash-url",
                "[submodule \"sub\"]\n\tpath = sub\n\turl = -oProxyCommand=x\n",
            ),
            (
                "helper-url",
                "[submodule \"sub\"]\n\tpath = sub\n\turl = ext::sh -c x\n",
            ),
            (
                "command",
                "[submodule \"sub\"]\n\tpath = sub\n\turl = ../child\n\tupdate = !touch pwned\n",
            ),
            (
                "control",
                "[submodule \"sub\"]\n\tpath = sub\n\turl = \"../ch\\bild\"\n",
            ),
            (
                "duplicate",
                "[submodule \"sub\"]\n\tpath = sub\n\turl = ../child\n[submodule \"b\"]\n\tpath = sub\n\turl = ../child\n",
            ),
        ];
        for (label, modules) in cases {
            let dir = fx.repo(&format!("hostile-{label}"))?;
            fx.commit(&dir, "x", "x\n", "base")?;
            fs::write(dir.join(".gitmodules"), modules)?;
            fx.git(&dir, &["add", ".gitmodules"])?;
            fx.git(
                &dir,
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("160000,{id},sub"),
                ],
            )?;
            let before = fs::read(dir.join(".git/config"))?;
            for args in [
                &["submodule", "init"][..],
                &["submodule", "update", "--init"],
                &["submodule", "status"],
                &["submodule", "foreach", "true"],
                &["status", "--short"],
            ] {
                let output = fx.rgit(&dir, args)?;
                if args[0] == "status" && output.status.success() {
                    // Status of an unpopulated gitlink does not consult names.
                    continue;
                }
                assert_eq!(
                    output.status.code(),
                    Some(128),
                    "{label} {args:?}: {output:?}"
                );
                assert_eq!(
                    fs::read(dir.join(".git/config"))?,
                    before,
                    "{label} {args:?}"
                );
                assert!(!dir.join(".git/modules").exists(), "{label} {args:?}");
                assert!(!dir.join("pwned").exists(), "{label}");
                assert!(!fx.root.join("hooks").exists(), "{label}");
            }
        }
        // A symlinked .gitmodules is never followed.
        #[cfg(unix)]
        {
            let dir = fx.repo("hostile-link")?;
            fx.commit(&dir, "x", "x\n", "base")?;
            fs::write(
                dir.join("real"),
                "[submodule \"sub\"]\n\tpath = sub\n\turl = ../child\n",
            )?;
            std::os::unix::fs::symlink("real", dir.join(".gitmodules"))?;
            fx.git(
                &dir,
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("160000,{id},sub"),
                ],
            )?;
            for args in [
                &["submodule", "status"][..],
                &["submodule", "update", "--init"],
            ] {
                let output = fx.rgit(&dir, args)?;
                assert_eq!(output.status.code(), Some(128), "{args:?}: {output:?}");
                assert!(!dir.join(".git/modules").exists());
            }
        }
        Ok(())
    })
}

#[cfg(debug_assertions)]
#[test]
fn interrupted_recursive_clone_and_update_resume_cleanly() -> Result {
    each(|fx| {
        fx.nested()?;
        let refs = format!("--ref-format={}", fx.refs);
        for cut in [
            "submodule.before-gitdir",
            "submodule.before-worktree",
            "submodule.update-before-integrate",
        ] {
            let name = format!("clone-{}", cut.replace('.', "-"));
            let dir = fx.root.join(&name);
            let interrupted = if cut == "submodule.update-before-integrate" {
                fx.rgit_ok(
                    &fx.root,
                    &["clone", &refs, "--recurse-submodules", "top", &name],
                )?;
                let mid = dir.join("d/mid");
                let before = fx.text(&mid, &["rev-parse", "HEAD"])?;
                fx.git(&mid, &["checkout", "-q", "HEAD~1"])?;
                let moved = fx.text(&mid, &["rev-parse", "HEAD"])?;
                let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
                command
                    .arg("-C")
                    .arg(&dir)
                    .args(["submodule", "update"])
                    .env("RGIT_FAILPOINT", format!("{cut}:error"));
                fx.env(&mut command);
                let output = command.output()?;
                assert_eq!(output.status.code(), Some(128), "{cut}: {output:?}");
                assert_eq!(fx.text(&mid, &["rev-parse", "HEAD"])?, moved);
                fx.git(&mid, &["fsck", "--strict"])?;
                before
            } else {
                let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
                command
                    .arg("-C")
                    .arg(&fx.root)
                    .args(["clone", &refs, "--recurse-submodules", "top", &name])
                    .env("RGIT_FAILPOINT", format!("{cut}:error"));
                fx.env(&mut command);
                let output = command.output()?;
                assert_eq!(output.status.code(), Some(128), "{cut}: {output:?}");
                // The superproject is published; the module is not checked out.
                fx.git(&dir, &["fsck", "--strict"])?;
                assert!(!dir.join("d/mid/.git").exists(), "{cut}");
                fx.text(&fx.root.join("top"), &["rev-parse", "HEAD:d/mid"])?
            };
            fx.rgit_ok(&dir, &["submodule", "update", "--init", "--recursive"])?;
            assert_eq!(
                fx.text(&dir.join("d/mid"), &["rev-parse", "HEAD"])?,
                interrupted
            );
            fx.git(&dir.join("d/mid/leaf"), &["fsck", "--strict"])?;
            assert_eq!(fx.text(&dir, &["status", "--porcelain=v2"])?, "", "{cut}");
        }
        Ok(())
    })
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_live_and_final_unmap_update_refuses_dirty_mapping() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for (hash, refs) in [("sha1", "files"), ("sha256", "reftable")] {
        for phase in ["live", "final-unmap"] {
            let Some(fx) = Fixture::new(hash, refs)? else {
                continue;
            };
            let child = fx.repo("child")?;
            fx.commit(&child, "mapped", &"a".repeat(4096), "a")?;
            let sup = fx.repo("sup")?;
            fx.commit(&sup, "s", "s\n", "s")?;
            fx.git(&sup, &["submodule", "add", "-q", "../child", "child"])?;
            fx.git(&sup, &["commit", "-q", "-m", "add"])?;
            let next = fx.commit(&child, "mapped", &"b".repeat(4096), "b")?;
            let module = sup.join("child");
            fx.git(&module, &["fetch", "-q"])?;
            fx.git(
                &sup,
                &[
                    "update-index",
                    "--cacheinfo",
                    &format!("160000,{next},child"),
                ],
            )?;
            let head = fx.text(&module, &["rev-parse", "HEAD"])?;
            let index = fs::read(sup.join(".git/index"))?;
            let mut command = Command::new("python3");
            command
                .arg(&helper)
                .arg(&module)
                .arg(phase)
                .arg("::command::")
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(&sup)
                .args(["submodule", "update", "--checkout", "child"])
                .arg("::command::")
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(&sup)
                .args(["submodule", "update", "--rebase", "child"]);
            fx.env(&mut command);
            let output = command.output()?;
            assert!(output.status.success(), "{output:?}");
            let evidence = String::from_utf8(output.stdout)?;
            if evidence.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                eprintln!("{evidence}");
                continue;
            }
            assert!(evidence.contains("STATUS PASS APFS"), "{evidence}");
            let results: Vec<_> = evidence
                .lines()
                .filter(|line| line.starts_with("RESULT "))
                .collect();
            assert_eq!(results.len(), 2, "{evidence}");
            assert!(
                results.iter().all(|line| line.starts_with("RESULT 128 ")),
                "{evidence}"
            );
            assert_eq!(fx.text(&module, &["rev-parse", "HEAD"])?, head);
            assert_eq!(index, fs::read(sup.join(".git/index"))?);
            assert_eq!(fs::read(module.join("mapped"))?, vec![b'a' ^ 1; 4096]);
        }
    }
    Ok(())
}
