//! PWR-504: proactive verification of the Wave 21 commands (PWR-457
//! worktree/log/bisect, PWR-458 submodules, PWR-460 plumbing and REUC).
//! Every test here failed before its fix and compares rgit with black-box
//! C Git across SHA-1/SHA-256 and files/reftable fixtures.
#![forbid(unsafe_code)]

#[allow(unused_imports)]
use crate::support;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use support::{Result, git, git_command, rgit};

const MATRIX: [(&str, &str); 4] = [
    ("sha1", "files"),
    ("sha1", "reftable"),
    ("sha256", "files"),
    ("sha256", "reftable"),
];

fn init(root: &Path, hash: &str, refs: &str) -> Result<bool> {
    let mut args = vec!["init", "-q", "-b", "main", "--object-format", hash];
    if refs == "reftable" {
        args.push("--ref-format=reftable");
    }
    let output = git_command(root).args(&args).output()?;
    if output.status.success() {
        return Ok(true);
    }
    if refs == "reftable"
        && std::env::var_os("CI").is_none()
        && String::from_utf8_lossy(&output.stderr).contains("unknown option")
    {
        eprintln!("SKIP {hash}/{refs}: C Git lacks reftable fixtures");
        return Ok(false);
    }
    Err(format!("git {args:?}: {output:?}").into())
}

/// Commit everything with a distinct, increasing timestamp, so history
/// order never depends on how equal commit dates are tie-broken.
fn commit_all(root: &Path, subject: &str) -> Result {
    static CLOCK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tick = CLOCK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let date = format!("{} +0000", 1_767_225_600 + tick * 60);
    git(root, &["add", "-A"])?;
    let output = git_command(root)
        .args(["commit", "-q", "-m", subject])
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .output()?;
    assert!(
        output.status.success(),
        "commit {subject}: {}",
        text(&output)
    );
    Ok(())
}

fn rev(root: &Path, name: &str) -> Result<String> {
    Ok(String::from_utf8(git(root, &["rev-parse", name])?.stdout)?
        .trim_end()
        .to_owned())
}

fn text(output: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Run `args` with rgit and C Git and require identical status and stdout.
fn same_output(root: &Path, args: &[&str]) -> Result {
    let expected = git_command(root).args(args).output()?;
    let actual = rgit(root, args)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?}\nrgit: {}\ngit: {}",
        text(&actual),
        text(&expected)
    );
    assert_eq!(
        String::from_utf8_lossy(&actual.stdout),
        String::from_utf8_lossy(&expected.stdout),
        "{args:?}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// PWR-457: bisect with untracked files
// ---------------------------------------------------------------------------

/// The `bisect run` test program: this test binary re-entered with
/// `RGIT_WAVE21_BISECT_PROBE` set. It leaves untracked build output behind,
/// as real test scripts do, then reports `mapped >= 4` as bad.
#[test]
fn wave21_bisect_probe() -> Result {
    let Some(mode) = std::env::var_os("RGIT_WAVE21_BISECT_PROBE") else {
        return Ok(());
    };
    if mode == "threshold" {
        fs::write("build.out", b"artifact\n")?;
        let value = fs::read_to_string("mapped")?;
        let n = value
            .trim()
            .strip_prefix("number ")
            .ok_or("unexpected bisect fixture")?
            .parse::<u32>()?;
        std::process::exit(i32::from(n >= 4));
    }
    Err("unknown probe mode".into())
}

fn bisect_history(root: &Path) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    for i in 0..8 {
        fs::write(root.join("mapped"), format!("number {i}\n"))?;
        match i {
            0 => fs::write(root.join("gone"), b"tracked early\n")?,
            2 => fs::remove_file(root.join("gone"))?,
            _ => {}
        }
        commit_all(root, &format!("step {i}"))?;
        ids.push(rev(root, "HEAD")?);
    }
    Ok(ids)
}

fn rgit_bisect_run(root: &Path) -> Result<Output> {
    let exe = std::env::current_exe()?;
    Ok(Command::new(env!("CARGO_BIN_EXE_rgit"))
        .arg("-C")
        .arg(root)
        .args(["bisect", "run"])
        .arg(exe)
        .args(["--exact", "wave21_audit::wave21_bisect_probe", "--quiet"])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env("RGIT_WAVE21_BISECT_PROBE", "threshold")
        .output()?)
}

fn git_bisect_run(root: &Path) -> Result<Output> {
    let exe = std::env::current_exe()?;
    Ok(git_command(root)
        .args(["bisect", "run"])
        .arg(exe)
        .args(["--exact", "wave21_audit::wave21_bisect_probe", "--quiet"])
        .env("RGIT_WAVE21_BISECT_PROBE", "threshold")
        .output()?)
}

/// Finding W21-1: `bisect start/good/bad/run` refused any worktree with an
/// untracked file ("bisect requires a clean worktree and index"), so a test
/// script kept in the worktree, or one that leaves build output behind,
/// stopped the session. Git ignores untracked files and refuses only those
/// that a checkout would overwrite.
#[test]
fn bisect_ignores_untracked_files_but_refuses_overwriting_them() -> Result {
    for (hash, refs) in MATRIX {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        if !init(root, hash, refs)? {
            continue;
        }
        let ids = bisect_history(root)?;
        let expected = format!("{} is the first 'bad' commit", ids[4]);
        fs::write(root.join("notes.txt"), b"untracked notes\n")?;

        // C Git oracle: untracked files never block the session.
        git(root, &["bisect", "start", "HEAD", &ids[0]])?;
        let oracle = git_bisect_run(root)?;
        assert!(oracle.status.success(), "{}", text(&oracle));
        assert!(String::from_utf8(oracle.stdout)?.contains(&expected));
        git(root, &["bisect", "reset"])?;
        fs::remove_file(root.join("build.out"))?;

        let start = rgit(root, &["bisect", "start", "HEAD", &ids[0]])?;
        assert!(start.status.success(), "{hash}/{refs}: {}", text(&start));
        let run = rgit_bisect_run(root)?;
        assert!(run.status.success(), "{hash}/{refs}: {}", text(&run));
        assert!(
            String::from_utf8_lossy(&run.stdout).contains(&expected),
            "{hash}/{refs}: {}",
            text(&run)
        );
        assert_eq!(rev(root, "refs/bisect/bad")?, ids[4]);
        let reset = rgit(root, &["bisect", "reset"])?;
        assert!(reset.status.success(), "{}", text(&reset));
        assert_eq!(rev(root, "HEAD")?, ids[7]);
        assert_eq!(fs::read(root.join("notes.txt"))?, b"untracked notes\n");
        assert_eq!(fs::read(root.join("build.out"))?, b"artifact\n");
        fs::remove_file(root.join("build.out"))?;

        // Manual marks with untracked files present.
        let start = rgit(root, &["bisect", "start", &ids[7], &ids[0]])?;
        assert!(start.status.success(), "{}", text(&start));
        let good = rgit(root, &["bisect", "good"])?;
        assert!(good.status.success(), "{hash}/{refs}: {}", text(&good));
        let reset = rgit(root, &["bisect", "reset"])?;
        assert!(reset.status.success(), "{}", text(&reset));

        // An untracked file that the candidate tracks is never overwritten.
        fs::write(root.join("gone"), b"precious untracked\n")?;
        let refused = git_command(root)
            .args(["bisect", "start", &ids[2], &ids[0]])
            .output()?;
        assert!(!refused.status.success(), "{}", text(&refused));
        git(root, &["bisect", "reset"])?;
        let ours = rgit(root, &["bisect", "start", &ids[2], &ids[0]])?;
        assert!(!ours.status.success(), "{hash}/{refs}: {}", text(&ours));
        assert_eq!(fs::read(root.join("gone"))?, b"precious untracked\n");
        assert_eq!(rev(root, "HEAD")?, ids[7]);
        let _ = rgit(root, &["bisect", "reset"])?;
        fs::remove_file(root.join("gone"))?;
        fs::remove_file(root.join("notes.txt"))?;
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// PWR-457: log -L through merges
// ---------------------------------------------------------------------------

fn conflicting_merge(root: &Path, resolution: &[u8]) -> Result {
    fs::write(root.join("f"), b"1\n2\n3\n")?;
    commit_all(root, "base")?;
    git(root, &["checkout", "-q", "-b", "side"])?;
    fs::write(root.join("f"), b"1\nS\n3\n")?;
    commit_all(root, "side")?;
    git(root, &["checkout", "-q", "main"])?;
    fs::write(root.join("f"), b"1\nM\n3\n")?;
    commit_all(root, "mainedit")?;
    let merged = git_command(root)
        .args(["merge", "-q", "--no-edit", "side"])
        .output()?;
    assert!(!merged.status.success(), "fixture merge must conflict");
    fs::write(root.join("f"), resolution)?;
    commit_all(root, "merge")?;
    Ok(())
}

/// Finding W21-2: `log -L` omitted a merge that changes the range against
/// every parent (an evil or conflict-resolving merge), and with
/// `--first-parent` it rendered a patch for the merge. Git lists such a merge
/// without a patch and hides one that keeps a parent's range unchanged.
#[test]
fn log_line_range_lists_range_changing_merges_like_git() -> Result {
    for (hash, refs) in MATRIX {
        for resolution in [&b"1\nR\n3\n"[..], b"1\nS\n3\n"] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            if !init(root, hash, refs)? {
                continue;
            }
            conflicting_merge(root, resolution)?;
            for args in [
                &["log", "--format=%s", "-s", "-L2,2:f"][..],
                &["log", "--format=%s", "-L2,2:f"],
                &["log", "--format=%s", "-L2,2:f", "--first-parent"],
                &["log", "--format=%s", "-s", "-L1,3:f", "--first-parent"],
                &["log", "--format=%H %P", "-L1,1:f"],
            ] {
                same_output(root, args)?;
            }
        }
    }
    Ok(())
}

/// Finding W21-3: `log -L` stopped at a rename (the commit that renamed the
/// file was shown as a whole-file addition and nothing older followed).
/// Git follows the traced lines into the renamed-from path.
#[test]
fn log_line_range_follows_renames_like_git() -> Result {
    for (hash, refs) in MATRIX {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        if !init(root, hash, refs)? {
            continue;
        }
        fs::write(root.join("x"), b"a\nb\nc\nd\ne\nf\ng\nh\n")?;
        commit_all(root, "add")?;
        fs::write(root.join("x"), b"a\nB\nc\nd\ne\nf\ng\nh\n")?;
        commit_all(root, "edit")?;
        git(root, &["mv", "x", "y"])?;
        commit_all(root, "rename")?;
        git(root, &["mv", "y", "z"])?;
        fs::write(root.join("z"), b"a\nB\nC\nd\ne\nf\ng\nh\n")?;
        commit_all(root, "rename-and-edit")?;
        fs::write(root.join("z"), b"a\nB\nC2\nd\ne\nf\ng\nh\n")?;
        commit_all(root, "edit2")?;
        for args in [
            &["log", "--format=%s", "-s", "-L2,3:z"][..],
            &["log", "--format=%s", "-L2,3:z"],
            &["log", "--format=%s", "-L1,+2:z"],
            &["log", "--format=%s", "-L5,8:z"],
        ] {
            same_output(root, args)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// PWR-458: submodules
// ---------------------------------------------------------------------------

fn gitlink_fixture(root: &Path, hash: &str, refs: &str) -> Result<bool> {
    if !init(root, hash, refs)? {
        return Ok(false);
    }
    let tree = String::from_utf8(git(root, &["write-tree"])?.stdout)?;
    let commit = git_command(root)
        .args(["commit-tree", tree.trim(), "-m", "module"])
        .output()?;
    assert!(commit.status.success(), "{}", text(&commit));
    let commit = String::from_utf8(commit.stdout)?;
    git(
        root,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},m", commit.trim()),
        ],
    )?;
    Ok(true)
}

/// Finding W21-4: a relative `.gitmodules` URL failed ("submodule relative
/// URL without a remote path") when the superproject's remote is an
/// scp-like SSH URL (`git@host:org/repo.git`) or a URL without a path,
/// breaking `submodule init`, `update --init`, `sync` and recursive clones
/// for the most common GitHub setup.
#[test]
fn relative_submodule_urls_resolve_against_scp_like_remotes_like_git() -> Result {
    let cases = [
        ("git@github.com:org/super.git", "../sub"),
        ("git@github.com:org/super.git", "./sub"),
        ("git@github.com:org/super.git", "../../sub"),
        ("git@github.com:org/super", "../sub"),
        ("host:super.git", "../sub"),
        ("host:a/b/super", "../../sub"),
        ("host:/abs/super", "../sub"),
        ("host:/abs/super", "./nested/sub"),
        ("ssh://host", "./sub"),
        ("https://host", "./sub"),
        ("https://host/", "./sub"),
        ("https://host/a/super.git", "../sub"),
        ("ssh://git@host:22/a/b", "../../sub"),
    ];
    for (hash, refs) in MATRIX {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        if !gitlink_fixture(root, hash, refs)? {
            continue;
        }
        for (remote, url) in cases {
            git(
                root,
                &["config", "-f", ".gitmodules", "submodule.m.path", "m"],
            )?;
            git(
                root,
                &["config", "-f", ".gitmodules", "submodule.m.url", url],
            )?;
            git(root, &["config", "remote.origin.url", remote])?;
            let _ = git_command(root)
                .args(["config", "--remove-section", "submodule.m"])
                .output()?;
            git(root, &["submodule", "init", "-q"])?;
            let expected = rev_config(root, "submodule.m.url")?;
            git(root, &["config", "--remove-section", "submodule.m"])?;
            let ours = rgit(root, &["submodule", "init"])?;
            assert!(
                ours.status.success(),
                "{hash}/{refs} {remote} + {url}: {}",
                text(&ours)
            );
            assert_eq!(
                rev_config(root, "submodule.m.url")?,
                expected,
                "{hash}/{refs} {remote} + {url}"
            );
        }
        // A URL that escapes the remote root stays refused (fail closed),
        // where Git would invent a host such as `ssh://sub`.
        git(
            root,
            &["config", "-f", ".gitmodules", "submodule.m.url", "../sub"],
        )?;
        git(root, &["config", "remote.origin.url", "https://host"])?;
        let _ = git_command(root)
            .args(["config", "--remove-section", "submodule.m"])
            .output()?;
        let refused = rgit(root, &["submodule", "init"])?;
        assert!(!refused.status.success(), "{}", text(&refused));
        assert!(
            git_command(root)
                .args(["config", "submodule.m.url"])
                .output()?
                .stdout
                .is_empty()
        );
    }
    Ok(())
}

fn rev_config(root: &Path, key: &str) -> Result<String> {
    Ok(String::from_utf8(git(root, &["config", key])?.stdout)?
        .trim_end()
        .to_owned())
}

fn file_protocol(root: &Path, args: &[&str]) -> Result<Output> {
    let output = git_command(root)
        .args(["-c", "protocol.file.allow=always"])
        .args(args)
        .output()?;
    assert!(output.status.success(), "{args:?}: {}", text(&output));
    Ok(output)
}

/// top -> mid -> leaf, with `submodule.leaf.ignore = all` in mid's
/// `.gitmodules`.
fn nested_modules(base: &Path, hash: &str, refs: &str) -> Result<bool> {
    for name in ["leaf", "mid", "top"] {
        let repo = base.join(name);
        fs::create_dir(&repo)?;
        if !init(&repo, hash, refs)? {
            return Ok(false);
        }
        fs::write(repo.join("f"), name)?;
        commit_all(&repo, name)?;
    }
    let (mid, top) = (base.join("mid"), base.join("top"));
    file_protocol(&mid, &["submodule", "add", "-q", "../leaf", "leaf"])?;
    git(
        &mid,
        &[
            "config",
            "-f",
            ".gitmodules",
            "submodule.leaf.ignore",
            "all",
        ],
    )?;
    commit_all(&mid, "leaf")?;
    file_protocol(&top, &["submodule", "add", "-q", "../mid", "mid"])?;
    commit_all(&top, "mid")?;
    file_protocol(
        &top,
        &["submodule", "update", "--init", "--recursive", "-q"],
    )?;
    Ok(true)
}

/// Findings W21-5 and W21-6: a superproject's status forced its own ignore
/// mode onto nested modules, overriding their `.gitmodules` `ignore`
/// settings; and `status -uno` still reported untracked content inside a
/// submodule (`S..U`). Git keeps each nested module's own setting and hides
/// submodule untracked content with `-uno`.
#[test]
fn nested_submodule_status_honours_own_ignore_and_untracked_mode() -> Result {
    for (hash, refs) in MATRIX {
        let fixture = tempfile::tempdir()?;
        let base = fixture.path();
        if !nested_modules(base, hash, refs)? {
            continue;
        }
        let top = base.join("top");
        let views: [&[&str]; 4] = [
            &["status", "--porcelain=2"],
            &["status", "--porcelain=2", "-uno"],
            &["status", "--porcelain=2", "--ignore-submodules=none"],
            &["status", "--porcelain=2", "--ignore-submodules=untracked"],
        ];
        // A staged change inside leaf, which mid ignores.
        fs::write(top.join("mid/leaf/f"), b"changed\n")?;
        git(&top.join("mid/leaf"), &["add", "f"])?;
        for args in views {
            same_output(&top, args)?;
        }
        git(&top.join("mid/leaf"), &["reset", "-q", "--hard"])?;
        // Untracked content inside mid and inside leaf.
        fs::write(top.join("mid/untracked"), b"u\n")?;
        fs::write(top.join("mid/leaf/untracked"), b"u\n")?;
        for args in views {
            same_output(&top, args)?;
        }
        fs::remove_file(top.join("mid/untracked"))?;
        for args in views {
            same_output(&top, args)?;
        }
    }
    Ok(())
}

/// Finding W21-7: `submodule update --init` in a linked worktree reused the
/// main worktree's `modules/<name>` repository and rewrote its
/// `core.worktree` to the linked checkout, silently redirecting the main
/// checkout's submodule. rgit has no per-worktree module repositories, so
/// it now refuses before the first write.
#[test]
fn submodule_checkout_in_linked_worktree_never_repoints_main_module() -> Result {
    for (hash, refs) in MATRIX {
        let fixture = tempfile::tempdir()?;
        let base = fixture.path();
        if !nested_modules(base, hash, refs)? {
            continue;
        }
        let top = base.join("top");
        let linked = base.join("linked");
        let linked_arg = linked.to_str().ok_or("linked path")?;
        git(
            &top,
            &["worktree", "add", "-q", "--detach", linked_arg, "HEAD"],
        )?;
        let config = top.join(".git/modules/mid/config");
        let before = fs::read(&config)?;
        let output = rgit(&linked, &["submodule", "update", "--init"])?;
        assert!(!output.status.success(), "{hash}/{refs}: {}", text(&output));
        assert_eq!(fs::read(&config)?, before, "{hash}/{refs}");
        let output = rgit(&linked, &["submodule", "update", "--init", "--", "mid"])?;
        assert!(!output.status.success(), "{}", text(&output));
        assert_eq!(fs::read(&config)?, before);
        assert!(!linked.join("mid/f").exists());
        let toplevel = git(&top.join("mid"), &["rev-parse", "--show-toplevel"])?.stdout;
        assert_eq!(
            Path::new(String::from_utf8(toplevel)?.trim_end()).canonicalize()?,
            top.join("mid").canonicalize()?
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// PWR-460: plumbing and resolve-undo
// ---------------------------------------------------------------------------

fn reflog_subjects(root: &Path) -> Result<Vec<String>> {
    let output = git_command(root)
        .args(["reflog", "show", "--format=%gs", "HEAD"])
        .output()?;
    Ok(String::from_utf8(output.stdout)?
        .lines()
        .map(str::to_owned)
        .collect())
}

fn rgit_without_identity(root: &Path, args: &[&str]) -> Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_rgit"))
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_COMMITTER_NAME")
        .env_remove("GIT_COMMITTER_EMAIL")
        .env_remove("GIT_AUTHOR_NAME")
        .env_remove("GIT_AUTHOR_EMAIL")
        .env_remove("EMAIL")
        .output()?)
}

/// Finding W21-8: `symbolic-ref HEAD <ref>` without `-m` failed with
/// "committer identity unknown" when no identity is configured, failed to
/// parse `core.logAllRefUpdates=always`, and never logged in a bare
/// repository with `core.logAllRefUpdates=true`. Git logs each of these.
#[test]
fn symbolic_ref_implicit_head_log_matches_git() -> Result {
    for (hash, refs) in MATRIX {
        for (bare, setting) in [
            (false, None),
            (false, Some("always")),
            (true, Some("true")),
            (false, Some("false")),
        ] {
            let mut entries = Vec::new();
            for driver in ["git", "rgit"] {
                let fixture = tempfile::tempdir()?;
                let root = fixture.path();
                if !init(root, hash, refs)? {
                    continue;
                }
                fs::write(root.join("f"), b"base\n")?;
                commit_all(root, "base")?;
                git(root, &["branch", "other"])?;
                let root = if bare {
                    let bare = fixture.path().join("bare.git");
                    let path = bare.to_str().ok_or("bare path")?;
                    let format = format!("--ref-format={refs}");
                    git(root, &["clone", "-q", "--bare", &format, ".", path])?;
                    bare
                } else {
                    root.to_path_buf()
                };
                if let Some(value) = setting {
                    git(&root, &["config", "core.logAllRefUpdates", value])?;
                }
                let before = reflog_subjects(&root)?.len();
                let output = if driver == "git" {
                    git_command(&root)
                        .args(["symbolic-ref", "HEAD", "refs/heads/other"])
                        .env_remove("GIT_COMMITTER_NAME")
                        .env_remove("GIT_COMMITTER_EMAIL")
                        .output()?
                } else {
                    rgit_without_identity(&root, &["symbolic-ref", "HEAD", "refs/heads/other"])?
                };
                assert!(
                    output.status.success(),
                    "{driver} {hash}/{refs} bare={bare} {setting:?}: {}",
                    text(&output)
                );
                assert_eq!(
                    String::from_utf8(git(&root, &["symbolic-ref", "HEAD"])?.stdout)?,
                    "refs/heads/other\n"
                );
                entries.push(reflog_subjects(&root)?.len() - before);
            }
            if let [expected, actual] = entries[..] {
                assert_eq!(
                    actual, expected,
                    "{hash}/{refs} bare={bare} {setting:?}: new HEAD reflog entries"
                );
            }
        }
    }
    Ok(())
}

/// Finding W21-9: `merge-file` ignored `merge.conflictStyle` inside a
/// repository (Git uses it as the default for `--diff3`/`--zdiff3`) and
/// accepted an unknown style that Git rejects with exit 128.
#[test]
fn merge_file_uses_configured_conflict_style_like_git() -> Result {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    init(root, "sha1", "files")?;
    fs::write(root.join("base"), b"a\nb\nc\nd\ne\n")?;
    fs::write(root.join("ours"), b"a\nO\nc\nd\nE1\n")?;
    fs::write(root.join("theirs"), b"a\nT\nc\nd\nE2\n")?;
    for style in ["merge", "diff3", "zdiff3", "Diff3", "bogus"] {
        git(root, &["config", "merge.conflictStyle", style])?;
        same_output(root, &["merge-file", "-p", "ours", "base", "theirs"])?;
        same_output(
            root,
            &["merge-file", "-p", "--diff3", "ours", "base", "theirs"],
        )?;
    }
    Ok(())
}

fn resolved_merge(root: &Path) -> Result {
    fs::write(root.join("f"), b"1\n2\n3\n")?;
    fs::write(root.join("g"), b"g\n")?;
    commit_all(root, "base")?;
    git(root, &["checkout", "-q", "-b", "side"])?;
    fs::write(root.join("f"), b"1\nS\n3\n")?;
    commit_all(root, "side")?;
    git(root, &["checkout", "-q", "main"])?;
    fs::write(root.join("f"), b"1\nM\n3\n")?;
    commit_all(root, "mainedit")?;
    let merged = git_command(root)
        .args(["merge", "-q", "--no-edit", "side"])
        .output()?;
    assert!(!merged.status.success());
    fs::write(root.join("f"), b"1\nR\n3\n")?;
    commit_all(root, "merge")?;
    Ok(())
}

/// Finding W21-10: a mixed `reset` rewrote the index without its
/// resolve-undo (`REUC`) records, so `checkout -m` / `update-index
/// --unresolve` could no longer re-create the conflict. Git keeps them for
/// mixed and soft resets and discards them for `reset --hard`.
#[test]
fn mixed_reset_keeps_resolve_undo_like_git() -> Result {
    for (hash, refs) in MATRIX {
        for mode in ["--mixed", "--soft", "--hard"] {
            let mut views = Vec::new();
            for driver in ["git", "rgit"] {
                let fixture = tempfile::tempdir()?;
                let root = fixture.path();
                if !init(root, hash, refs)? {
                    continue;
                }
                resolved_merge(root)?;
                assert_eq!(
                    git(root, &["ls-files", "--resolve-undo"])?
                        .stdout
                        .split(|&b| b == b'\n')
                        .filter(|line| !line.is_empty())
                        .count(),
                    3
                );
                let output = if driver == "git" {
                    git_command(root)
                        .args(["reset", "-q", mode, "HEAD~1"])
                        .output()?
                } else {
                    rgit(root, &["reset", mode, "HEAD~1"])?
                };
                assert!(
                    output.status.success(),
                    "{driver} {hash}/{refs} {mode}: {}",
                    text(&output)
                );
                views.push((
                    String::from_utf8(git(root, &["ls-files", "--resolve-undo"])?.stdout)?,
                    String::from_utf8(git(root, &["ls-files", "-s"])?.stdout)?,
                ));
                git(root, &["fsck", "--strict"])?;
            }
            if let [expected, actual] = &views[..] {
                assert_eq!(actual, expected, "{hash}/{refs} {mode}");
            }
        }
    }
    Ok(())
}
