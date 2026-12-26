//! Black-box C Git and native filesystem oracles for investigation workflows.

#[allow(unused_imports)]
use crate::support;

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
use support::{Result, git, git_command, rgit};

fn init(root: &Path, hash: &str, refs: &str) -> Result<bool> {
    let mut args = vec!["init", "-b", "main", "--object-format", hash];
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

fn invoke(root: &Path, args: &[&str], code: i32) -> Result<Output> {
    let output = rgit(root, args)?;
    assert_eq!(output.status.code(), Some(code), "{args:?}: {output:?}");
    Ok(output)
}

fn compare(root: &Path, args: &[&str]) -> Result {
    let expected = git(root, args)?.stdout;
    let actual = invoke(root, args, 0)?.stdout;
    assert_eq!(
        String::from_utf8_lossy(&actual),
        String::from_utf8_lossy(&expected),
        "{args:?}"
    );
    assert_eq!(actual, expected, "{args:?}");
    Ok(())
}

fn commit(root: &Path, subject: &str) -> Result {
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", subject])?;
    Ok(())
}

fn text(root: &Path, data: &[u8], subject: &str) -> Result {
    fs::write(root.join("mapped"), data)?;
    commit(root, subject)
}

fn rev(root: &Path, name: &str) -> Result<String> {
    Ok(String::from_utf8(git(root, &["rev-parse", name])?.stdout)?
        .trim_end()
        .to_owned())
}

#[test]
fn blame_reflog_shortlog_and_revision_diff_match_c_git() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            if !init(root, hash, refs)? {
                continue;
            }
            fs::create_dir(root.join("dir"))?;
            fs::write(root.join("dir/a"), b"base a\n")?;
            text(root, b"top\nalpha\nbeta\ngamma\ndelta\nbottom\n", "base")?;
            git(root, &["branch", "base"])?;
            git(root, &["switch", "-c", "side"])?;
            fs::write(
                root.join("mapped"),
                b"top\nalpha\nbeta\ngamma\ndelta\nside\n",
            )?;
            git(root, &["add", "mapped"])?;
            let other = git_command(root)
                .env("GIT_AUTHOR_NAME", "Other")
                .env("GIT_AUTHOR_EMAIL", "other@example.invalid")
                .args(["commit", "-m", "side"])
                .output()?;
            assert!(other.status.success(), "{other:?}");
            git(root, &["switch", "main"])?;
            fs::write(root.join("dir/a"), b"main a\n")?;
            text(root, b"main\nalpha\nbeta\ngamma\ndelta\nbottom\n", "main")?;
            git(root, &["merge", "--no-ff", "-m", "join histories", "side"])?;
            git(root, &["mv", "mapped", "renamed"])?;
            git(root, &["commit", "-m", "rename"])?;
            git(root, &["config", "core.abbrev", "10"])?;
            for args in [
                &["blame", "--porcelain", "HEAD", "--", "renamed"][..],
                &["blame", "--line-porcelain", "-L", "2,5", "HEAD", "renamed"],
                &["blame", "--porcelain", "--", "renamed"],
                &["reflog", "show", "-n", "3", "--oneline", "HEAD"],
                &["reflog", "-n", "2", "--oneline", "refs/heads/main"],
                &["shortlog", "-s", "-e", "-n", "HEAD"],
                &["shortlog", "HEAD"],
                &[
                    "diff",
                    "base",
                    "HEAD",
                    "--name-status",
                    "--no-renames",
                    "-z",
                    "--",
                    "dir/",
                ],
                &[
                    "diff",
                    "base",
                    "HEAD",
                    "--name-only",
                    "--no-renames",
                    "--",
                    "absent",
                ],
            ] {
                compare(root, args)?;
            }
            // A range may end past the file, but not start there.
            compare(root, &["blame", "-L", "1,999", "HEAD", "renamed"])?;
            let invalid = invoke(root, &["blame", "-L", "999", "HEAD", "renamed"], 128)?;
            assert!(invalid.stdout.is_empty());
            let missing = invoke(root, &["blame", "HEAD", "misspelled"], 128)?;
            assert!(missing.stdout.is_empty());
            fs::write(root.join("renamed"), b"\0binary")?;
            compare(root, &["blame", "-s", "-l", "--", "renamed"])?;
            fs::write(root.join("renamed"), b"worktree\n")?;
            fs::write(root.join("dir/a"), b"staged a\n")?;
            git(root, &["add", "dir/a"])?;
            fs::write(root.join("dir/a"), b"unstaged a\n")?;
            compare(root, &["diff", "HEAD", "--name-status", "-z", "--", "dir/"])?;
            compare(
                root,
                &[
                    "diff",
                    "--staged",
                    "base",
                    "--name-status",
                    "-z",
                    "--",
                    "dir",
                ],
            )?;
            let quiet = invoke(root, &["diff", "base", "HEAD", "--quiet", "--", "dir"], 1)?;
            assert!(quiet.stdout.is_empty());
            let patch = invoke(root, &["diff", "base", "HEAD", "--", "dir"], 0)?.stdout;
            let checkout = tempfile::tempdir()?;
            git(
                checkout.path(),
                &[
                    "clone",
                    "--quiet",
                    root.to_str().ok_or("UTF-8 fixture")?,
                    ".",
                ],
            )?;
            git(checkout.path(), &["checkout", "--quiet", "base"])?;
            let file = fixture.path().join("patch");
            fs::write(&file, patch)?;
            git(
                checkout.path(),
                &["apply", file.to_str().ok_or("UTF-8 patch")?],
            )?;
            assert_eq!(fs::read(checkout.path().join("dir/a"))?, b"main a\n");
        }
    }
    Ok(())
}

#[test]
fn bundles_round_trip_and_require_prerequisite_objects() -> Result {
    for hash in ["sha1", "sha256"] {
        let fixture = tempfile::tempdir()?;
        let source = fixture.path().join("source");
        let receiver = fixture.path().join("receiver");
        let clone = fixture.path().join("clone");
        for dir in [&source, &receiver, &clone] {
            fs::create_dir(dir)?;
        }
        init(&source, hash, "files")?;
        init(&receiver, hash, "files")?;
        let mut data = (0..3000)
            .flat_map(|i| format!("line numbered {i:04} with repeated text\n").into_bytes())
            .collect::<Vec<_>>();
        text(&source, &data, "base")?;
        git(&source, &["branch", "base"])?;
        data[1000..1010].fill(b'x');
        text(&source, &data, "tip")?;
        git(&source, &["tag", "-a", "v1", "-m", "tag"])?;
        let parent = fixture.path().to_str().ok_or("UTF-8 fixture")?;
        let native = format!("{parent}/native.bundle");
        let native_delta = format!("{parent}/native-delta.bundle");
        let full = format!("{parent}/c-git.bundle");
        let base = format!("{parent}/base.bundle");
        let delta = format!("{parent}/incremental.bundle");
        invoke(&source, &["bundle", "create", &native, "--all"], 0)?;
        git(&source, &["bundle", "verify", &native])?;
        git(&clone, &["clone", "--quiet", &native, "."])?;
        assert_eq!(rev(&clone, "HEAD")?, rev(&source, "HEAD")?);
        assert_eq!(fs::read(clone.join("mapped"))?, data);
        assert_eq!(rev(&clone, "v1")?, rev(&source, "v1")?);
        invoke(
            &source,
            &["bundle", "create", &native_delta, "main", "^base"],
            0,
        )?;
        git(&source, &["bundle", "verify", &native_delta])?;
        git(&source, &["bundle", "create", &full, "--all"])?;
        git(&source, &["bundle", "create", &base, "base"])?;
        git(&source, &["bundle", "create", &delta, "main", "^base"])?;
        invoke(&receiver, &["bundle", "verify", &full], 0)?;
        compare(&receiver, &["bundle", "list-heads", &delta])?;
        let bad = invoke(&receiver, &["bundle", "unbundle", &delta], 128)?;
        assert!(bad.stdout.is_empty());
        assert_eq!(fs::read_dir(receiver.join(".git/objects/pack"))?.count(), 0);
        invoke(&receiver, &["bundle", "unbundle", &base], 0)?;
        invoke(&receiver, &["bundle", "verify", &delta], 0)?;
        invoke(&receiver, &["bundle", "unbundle", &delta], 0)?;
        // Unbundle publishes only objects. C Git independently names and checks the tip.
        let tip = rev(&source, "main")?;
        assert!(!receiver.join(".git/refs/heads/main").exists());
        git(&receiver, &["update-ref", "refs/heads/main", &tip])?;
        git(&receiver, &["fsck", "--strict"])?;
        assert_eq!(git(&receiver, &["show", "main:mapped"])?.stdout, data);
        let mut corrupt = fs::read(&full)?;
        let last = corrupt.last_mut().ok_or("empty fixture bundle")?;
        *last ^= 1;
        let corrupt_path = format!("{parent}/corrupt.bundle");
        fs::write(&corrupt_path, corrupt)?;
        let packs = fs::read_dir(receiver.join(".git/objects/pack"))?.count();
        invoke(&receiver, &["bundle", "unbundle", &corrupt_path], 128)?;
        assert_eq!(
            fs::read_dir(receiver.join(".git/objects/pack"))?.count(),
            packs
        );
    }
    Ok(())
}

#[test]
fn archives_extract_modes_symlinks_and_pax_paths() -> Result {
    for hash in ["sha1", "sha256"] {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().join("repo");
        fs::create_dir(&root)?;
        init(&root, hash, "files")?;
        git(&root, &["config", "tar.umask", "0022"])?;
        git(&root, &["config", "core.longpaths", "true"])?;
        #[cfg(not(windows))]
        let long_path = format!("dir/{}/{}/leaf", "a".repeat(130), "b".repeat(130));
        #[cfg(windows)]
        let long_path = format!("dir/{}", "a".repeat(130));
        fs::create_dir_all(root.join(&long_path).parent().ok_or("long path parent")?)?;
        fs::write(root.join(&long_path), b"long path contents\n")?;
        fs::write(root.join("program"), b"#!/bin/sh\n")?;
        git(&root, &["add", "."])?;
        git(&root, &["update-index", "--chmod=+x", "program"])?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&long_path, root.join("symlink"))?;
            git(&root, &["add", "symlink"])?;
        }
        git(&root, &["commit", "-m", "archive tree"])?;
        let dir = fixture.path().to_str().ok_or("UTF-8 fixture")?;
        let ours = format!("{dir}/native.tar.gz");
        let theirs = format!("{dir}/cgit.tar.gz");
        invoke(
            &root,
            &[
                "archive",
                "--format=tar.gz",
                "--prefix=export/",
                "-o",
                &ours,
                "HEAD",
            ],
            0,
        )?;
        git(
            &root,
            &[
                "archive",
                "--format=tar.gz",
                "--prefix=export/",
                "-o",
                &theirs,
                "HEAD",
            ],
        )?;
        assert_eq!(
            invoke(
                &root,
                &["archive", "--format=tar.gz", "--prefix=export/", "HEAD"],
                0
            )?
            .stdout,
            fs::read(&ours)?
        );
        let native = fixture.path().join("native");
        let oracle = fixture.path().join("oracle");
        for (tar, dest) in [(&ours, &native), (&theirs, &oracle)] {
            fs::create_dir(dest)?;
            let extracted = Command::new("tar")
                .current_dir(dest)
                .args(["-xf", tar])
                .output()?;
            assert!(extracted.status.success(), "{extracted:?}");
        }
        for path in [&long_path, "program"] {
            let path = Path::new("export").join(path);
            assert_eq!(fs::read(native.join(&path))?, fs::read(oracle.join(&path))?);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::metadata(native.join(&path))?.permissions().mode() & 0o777,
                    fs::metadata(oracle.join(&path))?.permissions().mode() & 0o777
                );
            }
        }
        #[cfg(unix)]
        assert_eq!(
            fs::read_link(native.join("export/symlink"))?,
            fs::read_link(oracle.join("export/symlink"))?
        );
        let selected = format!("{dir}/selected.tar");
        invoke(
            &root,
            &["archive", "-o", &selected, "HEAD^{tree}", "dir"],
            0,
        )?;
        let listed = Command::new("tar").args(["-tf", &selected]).output()?;
        assert!(listed.status.success(), "{listed:?}");
        let listed = String::from_utf8(listed.stdout)?;
        assert!(listed.lines().any(|line| line == long_path));
        assert!(!listed.contains("program"));
        assert!(
            invoke(&root, &["archive", "--prefix=../", "HEAD"], 128)?
                .stdout
                .is_empty()
        );
    }
    Ok(())
}

fn history(root: &Path, hash: &str) -> Result<Vec<String>> {
    init(root, hash, "files")?;
    bisect_commits(root)
}

fn bisect_commits(root: &Path) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    for i in 0..7 {
        text(
            root,
            format!("number {i}\n").as_bytes(),
            &format!("step {i}"),
        )?;
        ids.push(rev(root, "HEAD")?);
    }
    Ok(ids)
}

#[test]
fn bisect_runner_probe() -> Result {
    let Some(mode) = std::env::var_os("RGIT_TEST_BISECT_PROBE") else {
        return Ok(());
    };
    let mode = mode.to_str().ok_or("test mode must be UTF-8")?;
    let code = if mode == "threshold" {
        let text = fs::read_to_string("mapped")?;
        let n = text
            .trim()
            .strip_prefix("number ")
            .ok_or("unexpected bisect fixture")?
            .parse::<u32>()?;
        i32::from(n >= 4)
    } else {
        mode.parse()?
    };
    std::process::exit(code)
}

fn invoke_bisect_run(root: &Path, config: &[&str], mode: &str) -> Result<Output> {
    let exe = std::env::current_exe()?;
    Ok(Command::new(env!("CARGO_BIN_EXE_rgit"))
        .arg("-C")
        .arg(root)
        .args(config)
        .args(["bisect", "run"])
        .arg(exe)
        .args(["--exact", "investigation_interchange::bisect_runner_probe"])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env("RGIT_TEST_BISECT_PROBE", mode)
        .output()?)
}

#[test]
fn bisect_custom_terms_and_run_interoperate_with_git() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            if !init(root, hash, backend)? {
                continue;
            }
            let ids = bisect_commits(root)?;
            let start = [
                "bisect",
                "start",
                "--term-old=fast",
                "--term-new=slow",
                "HEAD",
                "HEAD~6",
            ];
            invoke(root, &start, 0)?;
            assert_eq!(fs::read(root.join(".git/BISECT_TERMS"))?, b"slow\nfast\n");
            for args in [
                &["bisect", "terms"][..],
                &["bisect", "terms", "--term-old"],
                &["bisect", "terms", "--term-new"],
                &["bisect", "log"],
            ] {
                compare(root, args)?;
            }
            git(root, &["bisect", "fast"])?;
            let before = git(root, &["bisect", "log"])?.stdout;
            let head = rev(root, "HEAD")?;
            let stopped = invoke_bisect_run(root, &[], "128")?;
            assert_eq!(stopped.status.code(), Some(128), "{stopped:?}");
            assert_eq!(git(root, &["bisect", "log"])?.stdout, before);
            assert_eq!(rev(root, "HEAD")?, head);
            let result = invoke_bisect_run(root, &[], "threshold")?;
            assert!(result.status.success(), "{result:?}");
            let expected = format!("{} is the first 'slow' commit", ids[4]);
            assert!(String::from_utf8(result.stdout)?.contains(&expected));
            assert_eq!(rev(root, "refs/bisect/slow")?, ids[4]);
            git(root, &["bisect", "reset"])?;

            git(root, &start)?;
            let exe = std::env::current_exe()?;
            let search = std::env::var_os("PATH").unwrap_or_default();
            let search = std::env::join_paths(
                std::iter::once(exe.parent().ok_or("test executable parent")?.to_path_buf())
                    .chain(std::env::split_paths(&search)),
            )?;
            let oracle = git_command(root)
                .args(["bisect", "run"])
                .arg(exe.file_name().ok_or("test executable name")?)
                .args(["--exact", "investigation_interchange::bisect_runner_probe"])
                .env("PATH", search)
                .env("RGIT_TEST_BISECT_PROBE", "threshold")
                .output()?;
            assert!(oracle.status.success(), "{oracle:?}");
            assert!(String::from_utf8(oracle.stdout)?.contains(&expected));
            invoke(root, &["bisect", "reset"], 0)?;

            git(root, &start)?;
            let skipped = invoke_bisect_run(root, &[], "125")?;
            assert_eq!(skipped.status.code(), Some(2), "{skipped:?}");
            let log = git(root, &["bisect", "log"])?.stdout;
            assert!(
                log.windows(b"git bisect skip ".len())
                    .any(|window| window == b"git bisect skip ")
            );
            invoke(root, &["bisect", "reset"], 0)?;

            invoke(
                root,
                &["bisect", "start", "--term-good=quick", "--term-bad=late"],
                0,
            )?;
            assert_eq!(
                invoke(root, &["bisect", "terms", "--term-good"], 0)?.stdout,
                b"quick\n"
            );
            invoke(root, &["bisect", "quick", &ids[0]], 0)?;
            invoke(root, &["bisect", "late", &ids[6]], 0)?;
            let bad = invoke_bisect_run(root, &[], "127")?;
            assert!(bad.status.success(), "{bad:?}");
            assert_eq!(rev(root, "refs/bisect/late")?, ids[1]);
            invoke(root, &["bisect", "reset"], 0)?;
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn bisect_run_requires_protected_trust_for_git_pointers() -> Result {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path().join("checkout");
    fs::create_dir(&root)?;
    history(&root, "sha1")?;
    invoke(&root, &["bisect", "start", "HEAD", "HEAD~6"], 0)?;
    git(&root, &["config", "safe.directory", "*"])?;
    let metadata = fixture.path().join("metadata");
    fs::rename(root.join(".git"), &metadata)?;
    fs::write(
        root.join(".git"),
        format!("gitdir: {}\n", metadata.display()),
    )?;
    let before = fs::read(metadata.join("BISECT_LOG"))?;
    let refused = invoke_bisect_run(&root, &[], "threshold")?;
    assert_eq!(refused.status.code(), Some(128), "{refused:?}");
    assert!(String::from_utf8(refused.stderr)?.contains("untrusted repository"));
    assert!(refused.stdout.is_empty());
    assert_eq!(fs::read(metadata.join("BISECT_LOG"))?, before);
    let safe = format!("safe.directory={}", root.canonicalize()?.display());
    let allowed = invoke_bisect_run(&root, &["-c", &safe], "threshold")?;
    assert!(allowed.status.success(), "{allowed:?}");
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn custom_bisect_terms_recover_across_ref_backends() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            for cut in [
                "bisect.after-journal",
                "bisect.after-head",
                "bisect.after-state-file",
                "bisect.before-journal-removal",
            ] {
                let fixture = tempfile::tempdir()?;
                let root = fixture.path();
                if !init(root, hash, backend)? {
                    continue;
                }
                let ids = bisect_commits(root)?;
                let actual = Command::new(env!("CARGO_BIN_EXE_rgit"))
                    .arg("-C")
                    .arg(root)
                    .args([
                        "bisect",
                        "start",
                        "--term-old=speed/fast",
                        "--term-new=speed/slow",
                        "HEAD",
                        "HEAD~6",
                    ])
                    .env("RGIT_FAILPOINT", format!("{cut}:error"))
                    .output()?;
                assert_eq!(
                    actual.status.code(),
                    Some(128),
                    "{hash}/{backend} {cut}: {actual:?}"
                );
                assert!(root.join(".git/rgit-bisect").is_file(), "{cut}");
                let replayed = invoke(root, &["bisect", "speed/fast"], 0)?;
                assert!(
                    replayed.stdout.starts_with(b"Recovered"),
                    "{cut}: {replayed:?}"
                );
                assert_eq!(rev(root, "HEAD")?, ids[3]);
                assert_eq!(rev(root, "refs/bisect/speed/slow")?, ids[6]);
                compare(root, &["bisect", "terms"])?;
                git(root, &["bisect", "reset"])?;
                git(root, &["fsck", "--strict"])?;
            }
        }
    }
    Ok(())
}

#[test]
fn bisect_interoperates_with_c_git_and_refuses_dirty_or_locked_state() -> Result {
    for hash in ["sha1", "sha256"] {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        let ids = history(root, hash)?;
        let start = ["bisect", "start", "HEAD", "HEAD~6"];
        fs::write(root.join("mapped"), b"uncommitted\n")?;
        invoke(root, &start, 128)?;
        assert!(!root.join(".git/BISECT_START").exists());
        git(root, &["reset", "--hard"])?;
        let held = root.join(".git/index.lock");
        fs::write(&held, b"foreign lock")?;
        invoke(root, &start, 128)?;
        assert_eq!(fs::read(&held)?, b"foreign lock");
        assert!(!root.join(".git/BISECT_START").exists());
        fs::remove_file(held)?;
        invoke(root, &start, 0)?;
        assert_eq!(rev(root, "HEAD")?, ids[3]);
        compare(root, &["bisect", "log"])?;
        git(root, &["bisect", "reset"])?;
        assert_eq!(rev(root, "HEAD")?, ids[6]);
        git(root, &start)?;
        let mut found = false;
        for _ in 0..6 {
            let current = rev(root, "HEAD")?;
            let index = ids
                .iter()
                .position(|id| id == &current)
                .ok_or("unknown checkout")?;
            let mark = if index < 4 { "good" } else { "bad" };
            let result = invoke(root, &["bisect", mark], 0)?;
            if String::from_utf8_lossy(&result.stdout).contains("first 'bad'") {
                assert!(result.stdout.starts_with(ids[4].as_bytes()));
                found = true;
                break;
            }
        }
        assert!(found);
        compare(root, &["bisect", "log"])?;
        invoke(root, &["bisect", "reset"], 0)?;
        assert_eq!(rev(root, "HEAD")?, ids[6]);
        assert_eq!(
            git(root, &["symbolic-ref", "HEAD"])?.stdout,
            b"refs/heads/main\n"
        );
        assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn bisect_recovers_each_persisted_transition_in_a_fresh_process() -> Result {
    for hash in ["sha1", "sha256"] {
        for cut in [
            "bisect.after-journal",
            "bisect.after-worktree",
            "bisect.after-index",
            "bisect.after-head",
            "bisect.after-state-file",
            "bisect.before-journal-removal",
        ] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            let ids = history(root, hash)?;
            let actual = Command::new(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(root)
                .args(["bisect", "start", "HEAD", "HEAD~6"])
                .env("RGIT_FAILPOINT", format!("{cut}:error"))
                .stdin(std::process::Stdio::null())
                .output()?;
            assert_eq!(actual.status.code(), Some(128), "{hash} {cut}: {actual:?}");
            assert!(root.join(".git/rgit-bisect").is_file(), "{cut}");
            invoke(root, &["bisect", "log"], 128)?;
            let replayed = invoke(root, &["bisect", "good"], 0)?;
            assert!(replayed.stdout.starts_with(b"Recovered"), "{hash} {cut}");
            assert!(!root.join(".git/rgit-bisect").exists(), "{cut}");
            assert_eq!(rev(root, "HEAD")?, ids[3], "{hash} {cut}");
            assert!(
                git(root, &["status", "--porcelain"])?.stdout.is_empty(),
                "{cut}"
            );
            compare(root, &["bisect", "log"])?;
            git(root, &["bisect", "reset"])?;
            assert_eq!(rev(root, "HEAD")?, ids[6], "{cut}");
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_live_and_final_unmap_bisect_refuses_dirty_mapping() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for hash in ["sha1", "sha256"] {
        for phase in ["live", "final-unmap"] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            text_after_init(root, hash)?;
            let head = rev(root, "HEAD")?;
            let index = fs::read(root.join(".git/index"))?;
            let output = Command::new("python3")
                .arg(&helper)
                .arg(root)
                .arg(phase)
                .arg("::command::")
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(root)
                .args(["bisect", "start", "HEAD", "HEAD~2"])
                .output()?;
            assert!(output.status.success(), "{output:?}");
            let evidence = String::from_utf8(output.stdout)?;
            if evidence.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                eprintln!("{evidence}");
                continue;
            }
            assert!(evidence.contains("STATUS PASS APFS"), "{evidence}");
            assert!(
                evidence.lines().any(|line| line.starts_with("RESULT 128 ")),
                "{evidence}"
            );
            assert_eq!(head, rev(root, "HEAD")?);
            assert_eq!(index, fs::read(root.join(".git/index"))?);
            for path in [
                "BISECT_START",
                "BISECT_LOG",
                "rgit-bisect",
                "refs/bisect/bad",
            ] {
                assert!(!root.join(".git").join(path).exists(), "{path}");
            }
            eprintln!("PASS native APFS bisect {hash} {phase}");
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn text_after_init(root: &Path, hash: &str) -> Result {
    init(root, hash, "files")?;
    for i in 0..3 {
        text(root, &vec![b'a' + i; 4096], &format!("mapped {i}"))?;
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[test]
fn native_apfs_live_and_final_unmap_bisect_refuses_dirty_mapping() {
    eprintln!("SKIP bisect live/final-unmap requires native APFS");
}

#[test]
#[cfg(unix)]
fn blame_follows_edited_renames_and_diff_treats_metacharacters_literally() -> Result {
    let repo = tempfile::tempdir()?;
    let root = repo.path();
    init(root, "sha1", "files")?;
    let contents = (0..10)
        .map(|i| format!("Unchanged unique line number {i:04}\n"))
        .collect::<String>();
    fs::write(root.join("origin"), &contents)?;
    fs::write(root.join("a[1]"), b"old\n")?;
    fs::write(root.join("a1"), b"old\n")?;
    commit(root, "base")?;
    git(root, &["mv", "origin", "destination"])?;
    let edited = contents.replace("0005", "edit");
    fs::write(root.join("destination"), edited)?;
    fs::write(root.join("a[1]"), b"new\n")?;
    fs::write(root.join("a1"), b"new\n")?;
    commit(root, "edited rename")?;
    compare(root, &["blame", "--porcelain", "HEAD", "destination"])?;
    assert_eq!(
        invoke(
            root,
            &["diff", "--name-only", "HEAD^", "HEAD", "--", "a[1]"],
            0
        )?
        .stdout,
        // C Git tries the literal name and then the glob, which also
        // selects `a1` (PWR-488).
        git(
            root,
            &["diff", "--name-only", "HEAD^", "HEAD", "--", "a[1]"]
        )?
        .stdout
    );
    std::os::unix::fs::symlink("destination", root.join("symlink"))?;
    commit(root, "add symlink")?;
    compare(root, &["blame", "HEAD", "symlink"])?;
    compare(root, &["blame", "--porcelain", "HEAD", "symlink"])?;
    compare(root, &["blame", "--porcelain", "symlink"])?;
    Ok(())
}

#[cfg(all(unix, debug_assertions))]
#[test]
fn bisect_process_abort_leaves_locks_and_replays_without_clobbering_foreign_changes() -> Result {
    use std::os::unix::process::ExitStatusExt;

    fn stale_locks(dir: &Path) -> Result<Vec<std::path::PathBuf>> {
        let mut locks = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                locks.extend(stale_locks(&entry.path())?);
            } else if entry.path().extension().is_some_and(|ext| ext == "lock") {
                locks.push(entry.path());
            }
        }
        locks.sort();
        Ok(locks)
    }

    for hash in ["sha1", "sha256"] {
        let repo = tempfile::tempdir()?;
        let root = repo.path();
        let ids = history(root, hash)?;
        let git_dir = root.join(".git");
        let start = ["bisect", "start", "HEAD", "HEAD~6"];
        let abort = Command::new(env!("CARGO_BIN_EXE_rgit"))
            .arg("-C")
            .arg(root)
            .args(start)
            .env("RGIT_FAILPOINT", "bisect.after-worktree")
            .output()?;
        assert_eq!(abort.status.signal(), Some(6), "{abort:?}");
        assert_eq!(rev(root, "HEAD")?, ids[6]);
        assert_eq!(fs::read(root.join("mapped"))?, b"number 3\n");
        git(root, &["fsck", "--strict"])?;
        let locks = stale_locks(&git_dir)?;
        assert!(locks.iter().any(|path| path.ends_with("HEAD.lock")));
        let refused = invoke(root, &["bisect", "good"], 128)?;
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("lock file exists"),
            "{refused:?}"
        );
        assert_eq!(stale_locks(&git_dir)?, locks);
        // Every matching lock was created by the terminated child in this
        // isolated fixture. Runtime must never make this ownership assumption.
        for lock in locks {
            fs::remove_file(lock)?;
        }
        fs::write(root.join("mapped"), b"new user edit\n")?;
        invoke(root, &["bisect", "good"], 128)?;
        assert_eq!(fs::read(root.join("mapped"))?, b"new user edit\n");
        assert!(git_dir.join("rgit-bisect").is_file());
        fs::write(root.join("mapped"), b"number 3\n")?;
        invoke(root, &["bisect", "good"], 0)?;
        assert_eq!(rev(root, "HEAD")?, ids[3]);
        git(root, &["bisect", "reset"])?;
        assert_eq!(rev(root, "HEAD")?, ids[6]);
    }
    Ok(())
}
