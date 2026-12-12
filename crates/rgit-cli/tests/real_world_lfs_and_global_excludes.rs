//! C Git oracles for object transfer, checkout conversion and standard ignores.
use crate::{
    support::{Result, git, git_command, rgit},
    transport_local::file_url,
};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};
use tempfile::{TempDir, tempdir};

struct Fixture {
    base: TempDir,
    repo: PathBuf,
}

impl Fixture {
    fn new(hash: &str, refs: &str) -> Result<Self> {
        let base = tempdir()?;
        let repo = base.path().join("repo");
        fs::create_dir(&repo)?;
        git(
            &repo,
            &[
                "init",
                "-b",
                "main",
                "--object-format",
                hash,
                &format!("--ref-format={refs}"),
            ],
        )?;
        Ok(Self { base, repo })
    }

    fn command(&self, ours: bool) -> Command {
        let mut cmd = if ours {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
            cmd.current_dir(&self.repo)
                .env_remove("GIT_CONFIG_PARAMETERS")
                .env_remove("GIT_CONFIG_COUNT");
            cmd
        } else {
            git_command(&self.repo)
        };
        cmd.env("HOME", self.base.path())
            .env("XDG_CONFIG_HOME", self.base.path().join("xdg"))
            .env("GIT_CONFIG_SYSTEM", self.base.path().join("system"))
            .env("GIT_CONFIG_NOSYSTEM", "0")
            .env("GIT_CONFIG_GLOBAL", self.base.path().join("global"));
        cmd
    }

    fn same(&self, args: &[&str]) -> Result<Output> {
        let expected = self.command(false).args(args).output()?;
        let actual = self.command(true).args(args).output()?;
        assert!(
            matches!(expected.status.code(), Some(0 | 1)),
            "{args:?}: {expected:?}"
        );
        assert_eq!(
            actual.status.code(),
            expected.status.code(),
            "{args:?}: {actual:?}"
        );
        assert_eq!(actual.stdout, expected.stdout, "{args:?}");
        Ok(actual)
    }

    fn global(&self, value: &str) -> Result {
        fs::write(
            self.base.path().join("global"),
            format!("[core]\n excludesFile = {value}\n"),
        )?;
        Ok(())
    }

    fn check(&self) -> Result {
        self.same(&["status", "--porcelain=v1", "-uall"])?;
        self.same(&["ls-files", "--others", "--exclude-standard"])?;
        Ok(())
    }
}

#[test]
fn global_excludes_match_git_across_formats() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let f = Fixture::new(hash, refs)?;
            fs::create_dir(f.repo.join(".claude"))?;
            let path = ".claude/settings.local.json";
            fs::write(f.repo.join(path), b"{}")?;
            let rules = f.base.path().join("asset-0");
            fs::write(&rules, b"# user\n**/.claude/settings.local.json\n")?;
            f.global(&rules.to_string_lossy().replace('\\', "/"))?;
            assert!(f.same(&["check-ignore", "-v", path])?.status.success());
            assert!(f.same(&["status", "--porcelain=v1"])?.stdout.is_empty());
            f.check()?;
            assert!(!f.same(&["ls-files", "--others"])?.stdout.is_empty());
        }
    }
    Ok(())
}

#[test]
fn config_precedence_and_relative_paths_match_git() -> Result {
    let f = Fixture::new("sha1", "files")?;
    let args = ["check-ignore", "-v", "item"];
    fs::write(f.repo.join("item"), b"")?;
    for source in ["system", "global", "command"] {
        fs::write(f.repo.join(source), b"item\n")?;
    }
    fs::write(
        f.base.path().join("system"),
        b"[core]\nexcludesFile=system\n",
    )?;
    assert!(f.same(&args)?.stdout.starts_with(b"system:"));
    f.global("global")?;
    assert!(f.same(&args)?.stdout.starts_with(b"global:"));
    assert!(
        f.same(&[
            "-c",
            "core.excludesFile=command",
            "check-ignore",
            "-v",
            "item"
        ])?
        .stdout
        .starts_with(b"command:")
    );
    f.check()?;
    Ok(())
}

#[test]
fn repository_paths_cannot_select_external_excludes() -> Result {
    for scope in ["--local", "--worktree", "onbranch"] {
        let f = Fixture::new("sha1", "files")?;
        fs::write(f.repo.join("item"), b"")?;
        fs::write(f.base.path().join("outside"), b"item\n")?;
        if scope == "onbranch" {
            fs::write(
                f.base.path().join("global"),
                b"[includeIf \"onbranch:main\"]\n path = selected\n",
            )?;
            fs::write(
                f.base.path().join("selected"),
                b"[core]\n excludesFile = ../outside\n",
            )?;
        } else {
            git(&f.repo, &["config", "extensions.worktreeConfig", "true"])?;
            git(
                &f.repo,
                &["config", scope, "core.excludesFile", "../outside"],
            )?;
        }
        for args in [
            &["status", "--porcelain"][..],
            &["add", "."],
            &["check-ignore", "-v", "item"],
            &["ls-files", "--others", "--exclude-standard"],
        ] {
            let out = f.command(true).args(args).output()?;
            assert_eq!(out.status.code(), Some(128), "{scope} {args:?}: {out:?}");
            assert!(out.stdout.is_empty());
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("unsupported"),
                "{out:?}"
            );
            assert!(!f.repo.join(".git/index").exists());
        }
    }
    Ok(())
}

#[test]
fn home_xdg_and_tilde_match_git() -> Result {
    let f = Fixture::new("sha1", "files")?;
    for dir in [".config/git", "xdg/git"] {
        fs::create_dir_all(f.base.path().join(dir))?;
        fs::write(f.base.path().join(dir).join("ignore"), b"hidden\n")?;
    }
    for xdg in [Some("xdg"), Some("xdg/"), None] {
        let check = |ours| {
            let mut cmd = f.command(ours);
            if let Some(dir) = xdg {
                cmd.env("XDG_CONFIG_HOME", f.base.path().join(dir));
            } else {
                cmd.env_remove("XDG_CONFIG_HOME");
            }
            cmd.env_remove("GIT_CONFIG_GLOBAL")
                .args(["check-ignore", "-v", "hidden"])
                .output()
        };
        let expected = check(false)?;
        assert!(expected.status.success());
        assert_eq!(check(true)?.stdout, expected.stdout);
    }
    fs::write(f.base.path().join("rules"), b"hidden\n")?;
    f.global("~/rules")?;
    let expanded = f.same(&["check-ignore", "-v", "hidden"])?;
    assert!(expanded.status.success());
    fs::rename(
        f.base.path().join("global"),
        f.base.path().join(".gitconfig"),
    )?;
    for ours in [false, true] {
        let output = f
            .command(ours)
            .env_remove("GIT_CONFIG_GLOBAL")
            .args(["check-ignore", "-v", "hidden"])
            .output()?;
        assert_eq!(output.stdout, expanded.stdout);
    }
    Ok(())
}

#[test]
fn missing_and_empty_paths_override_xdg() -> Result {
    let f = Fixture::new("sha1", "files")?;
    fs::create_dir_all(f.base.path().join("xdg/git"))?;
    fs::write(f.base.path().join("xdg/git/ignore"), b"hidden\n")?;
    fs::write(f.repo.join("hidden"), b"")?;
    assert!(f.same(&["check-ignore", "hidden"])?.status.success());
    assert_eq!(
        f.same(&["-c", "core.excludesFile=", "status", "--porcelain=v1"])?
            .stdout,
        b"?? hidden\n"
    );
    for value in ["~/missing", ""] {
        f.global(value)?;
        assert_eq!(f.same(&["check-ignore", "hidden"])?.status.code(), Some(1));
        f.check()?;
    }
    Ok(())
}

#[test]
fn nested_negations_match_git() -> Result {
    let f = Fixture::new("sha1", "files")?;
    f.global("~/rules")?;
    fs::write(f.base.path().join("rules"), b"*.tmp\nblocked/\n")?;
    fs::create_dir_all(f.repo.join(".git/info"))?;
    fs::write(f.repo.join(".git/info/exclude"), b"!show.tmp\n!again.tmp\n")?;
    fs::write(
        f.repo.join(".gitignore"),
        b"again.tmp\n!root.tmp\n!blocked/child\n",
    )?;
    fs::create_dir(f.repo.join("nested"))?;
    fs::create_dir(f.repo.join("blocked"))?;
    fs::write(f.repo.join("nested/.gitignore"), b"!again.tmp\nroot.tmp\n")?;
    for path in [
        "plain.tmp",
        "show.tmp",
        "again.tmp",
        "root.tmp",
        "nested/again.tmp",
        "nested/root.tmp",
        "blocked/child",
    ] {
        fs::write(f.repo.join(path), b"")?;
        f.same(&["check-ignore", "-v", path])?;
    }
    f.check()
}

#[test]
fn add_respects_global_rules_and_force() -> Result {
    let f = Fixture::new("sha1", "files")?;
    f.global("~/rules")?;
    fs::write(f.base.path().join("rules"), b"*.tmp\n")?;
    fs::write(f.repo.join("hidden.tmp"), b"hidden")?;
    fs::write(f.repo.join("visible"), b"visible")?;
    for ours in [false, true] {
        let refused = f.command(ours).args(["add", "hidden.tmp"]).output()?;
        assert_eq!(refused.status.code(), Some(1), "{refused:?}");
        success(f.command(ours).args(["add", "."]))?;
        assert_eq!(git(&f.repo, &["ls-files"])?.stdout, b"visible\n");
        success(f.command(ours).args(["add", "-f", "hidden.tmp"]))?;
        assert_eq!(
            git(&f.repo, &["ls-files"])?.stdout,
            b"hidden.tmp\nvisible\n"
        );
        fs::remove_file(f.repo.join(".git/index"))?;
    }
    Ok(())
}

#[test]
fn oversized_excludes_fail_before_staging() -> Result {
    let f = Fixture::new("sha1", "files")?;
    f.global("~/rules")?;
    fs::File::create(f.base.path().join("rules"))?.set_len(8 * 1024 * 1024 + 1)?;
    fs::write(f.repo.join("item"), b"")?;
    for args in [
        &["check-ignore", "item"][..],
        &["ls-files", "--others", "--exclude-standard"],
        &["status", "--porcelain"],
        &["add", "."],
    ] {
        let out = f.command(true).args(args).output()?;
        assert_eq!(out.status.code(), Some(128), "{args:?}: {out:?}");
        assert!(!f.repo.join(".git/index").exists());
    }
    assert!(f.same(&["ls-files", "--others"])?.status.success());
    Ok(())
}

fn success(cmd: &mut Command) -> Result {
    let output = cmd.output()?;
    assert!(output.status.success(), "{cmd:?}: {output:?}");
    Ok(())
}

fn compare_clones(f: &Fixture, args: &[&str], checkout: bool) -> Result {
    let pair = tempdir()?;
    let oracle = pair.path().join("git");
    let actual = pair.path().join("rgit");
    for (ours, destination) in [(false, &oracle), (true, &actual)] {
        success(
            f.command(ours)
                .current_dir(f.base.path())
                .arg("clone")
                .args(args)
                .arg(destination),
        )?;
        assert_eq!(destination.join("data.bin").exists(), checkout);
        assert!(
            !git_command(destination)
                .args(["config", "--local", "--get", "filter.x.smudge"])
                .output()?
                .status
                .success()
        );
    }
    for query in [
        &["rev-parse", "HEAD"][..],
        &["rev-list", "--count", "HEAD"],
        &["rev-parse", "--is-shallow-repository"],
        &["ls-files", "--stage"],
    ] {
        assert_eq!(
            git(&actual, query)?.stdout,
            git(&oracle, query)?.stdout,
            "{args:?} {query:?}"
        );
    }
    if checkout {
        let content = fs::read(oracle.join("data.bin"))?;
        assert_eq!(content, fs::read(f.repo.join("data.bin"))?);
        assert_eq!(fs::read(actual.join("data.bin"))?, content);
    }
    Ok(())
}

#[test]
fn transfer_ignores_source_filters_and_lfs_metadata() -> Result {
    let f = Fixture::new("sha1", "files")?;
    fs::write(f.repo.join(".gitattributes"), b"*.bin filter=x\n")?;
    for value in ["first", "second"] {
        fs::write(f.repo.join("data.bin"), value)?;
        git(&f.repo, &["add", "."])?;
        git(&f.repo, &["commit", "-m", value])?;
    }
    for (key, value) in [
        ("lfs.repositoryformatversion", "0"),
        ("lfs.https://example.invalid/info/lfs.access", "basic"),
        ("filter.x.smudge", "nonexistent-source-only-filter"),
        ("filter.x.required", "true"),
    ] {
        git(&f.repo, &["config", key, value])?;
    }
    compare_clones(&f, &["--no-checkout", "./repo"], false)?;
    compare_clones(&f, &["--depth=1", &file_url(&f.repo)?], true)?;
    compare_clones(&f, &["./repo"], true)?;
    let dest = f.base.path().join("fetch");
    success(f.command(true).current_dir(f.base.path()).args([
        "clone",
        "--no-checkout",
        "./repo",
        "fetch",
    ]))?;
    git(
        &f.repo,
        &[
            "-c",
            "filter.x.required=false",
            "commit",
            "--allow-empty",
            "-m",
            "third",
        ],
    )?;
    success(f.command(true).current_dir(&dest).args(["fetch", "origin"]))?;
    assert_eq!(
        git(&dest, &["rev-parse", "origin/main"])?.stdout,
        git(&f.repo, &["rev-parse", "HEAD"])?.stdout
    );
    Ok(())
}

#[test]
fn clone_closes_delayed_filter_before_publication() -> Result {
    let Some(python) = ["python3", "python"].into_iter().find(|program| {
        Command::new(program)
            .arg("--version")
            .output()
            .is_ok_and(|out| out.status.success())
    }) else {
        eprintln!("SKIP filter shutdown oracle: Python 3 unavailable");
        return Ok(());
    };
    let f = Fixture::new("sha1", "files")?;
    fs::write(f.repo.join(".gitattributes"), b"*.bin filter=fixture\n")?;
    fs::write(f.repo.join("delay.bin"), b"repo:delayed\n")?;
    git(&f.repo, &["add", "."])?;
    git(&f.repo, &["commit", "-m", "delayed smudge"])?;

    // Unix lets the clone rename a child's working directory. Check the
    // original staging path at shutdown so that ordering is observable there too.
    let script = f.base.path().join("mock.py");
    fs::write(
        &script,
        concat!(
            "import atexit, os\n",
            "staging = os.getcwd()\n",
            "atexit.register(lambda: log_event(b'private' if os.path.isdir(staging) else b'published'))\n",
            include_str!("filter_support/mock.py")
        ),
    )?;
    let log = f.base.path().join("packets");
    let quote = |p: &std::path::Path| format!("'{}'", p.to_string_lossy().replace('\'', "'\\''"));
    let driver = format!(
        "filter.fixture.process={python} {} process {}",
        quote(&script),
        quote(&log)
    );
    success(f.command(true).current_dir(f.base.path()).args([
        "-c",
        &driver,
        "-c",
        "filter.fixture.required=true",
        "clone",
        "./repo",
        "dest",
    ]))?;
    assert_eq!(
        fs::read(f.base.path().join("dest/delay.bin"))?,
        b"work:delayed\n"
    );
    let events = fs::read_to_string(log)?;
    assert!(events.ends_with("eof:\nprivate:\n"), "{events}");
    Ok(())
}

#[test]
fn clone_smudges_real_lfs_pointers_with_global_driver() -> Result {
    if !Command::new("git-lfs")
        .arg("version")
        .output()
        .is_ok_and(|out| out.status.success())
    {
        eprintln!("SKIP real Git LFS clone: git-lfs unavailable");
        return Ok(());
    }
    let f = Fixture::new("sha1", "files")?;
    let storage = f.base.path().join("objects");
    fs::write(
        f.base.path().join("global"),
        format!(
            "[filter \"lfs\"]\n process = git-lfs filter-process\n required = true\n[lfs]\n storage = \"{}\"\n",
            storage.to_string_lossy().replace('\\', "/")
        ),
    )?;
    fs::write(
        f.repo.join(".gitattributes"),
        b"*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )?;
    let data = b"large\0binary\n".repeat(512);
    fs::write(f.repo.join("data.bin"), &data)?;
    success(f.command(false).args(["add", "."]))?;
    success(f.command(false).args(["commit", "-m", "pointer"]))?;
    assert!(
        git(&f.repo, &["show", "HEAD:data.bin"])?
            .stdout
            .starts_with(b"version https://git-lfs.github.com/spec/v1\n")
    );
    git(&f.repo, &["config", "lfs.repositoryformatversion", "0"])?;
    git(
        &f.repo,
        &["config", "filter.lfs.process", "git-lfs filter-process"],
    )?;
    compare_clones(&f, &["--no-checkout", "./repo"], false)?;
    compare_clones(&f, &["--depth=1", &file_url(&f.repo)?], true)?;
    compare_clones(&f, &["./repo"], true)?;
    Ok(())
}

#[test]
fn untrusted_local_smudge_cannot_run() -> Result {
    let f = Fixture::new("sha1", "files")?;
    fs::write(f.repo.join(".gitattributes"), b"*.bin filter=x\n")?;
    fs::write(f.repo.join("data.bin"), b"original")?;
    git(&f.repo, &["add", "."])?;
    git(
        &f.repo,
        &["config", "filter.x.smudge", "nonexistent-untrusted-filter"],
    )?;
    git(&f.repo, &["config", "filter.x.required", "true"])?;
    git(&f.repo, &["config", "safe.directory", "*"])?;
    let gitdir = f.base.path().join("separate");
    fs::rename(f.repo.join(".git"), &gitdir)?;
    fs::write(
        f.repo.join(".git"),
        format!("gitdir: {}\n", gitdir.display()),
    )?;
    fs::remove_file(f.repo.join("data.bin"))?;
    let result = rgit(&f.repo, &["checkout", "--", "data.bin"])?;
    assert_eq!(result.status.code(), Some(128), "{result:?}");
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("untrusted repository"),
        "{result:?}"
    );
    assert!(!f.repo.join("data.bin").exists());
    Ok(())
}
