//! Git 2.98 defaults and concurrent update-ref interoperability.
use crate::support::{Result, git, git_command, rgit, rgit_subprocess};
use std::{fs, io::Write, path::Path, process::Stdio};

#[test]
fn blame_defaults_are_root_relative_and_reset_in_argument_order() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
        fs::create_dir(root.join("sub"))?;
        for text in ["line number one\n", "line number one!\n"] {
            fs::write(root.join("sub/f"), text)?;
            git(root, &["add", "sub/f"])?;
            git(root, &["commit", "-qm", text])?;
        }
        let raw = git(root, &["blame", "-s", "HEAD", "--", "sub/f"])?.stdout;
        let oid = git(root, &["rev-parse", "HEAD"])?.stdout;
        fs::write(root.join("explicit"), &oid)?;
        fs::write(root.join("empty"), b"")?;
        let ignored = git(
            root,
            &[
                "blame",
                "-s",
                "--ignore-revs-file",
                "explicit",
                "HEAD",
                "--",
                "sub/f",
            ],
        )?
        .stdout;
        assert_ne!(raw, ignored);
        fs::write(root.join(".git-blame-ignore-revs"), &oid)?;
        let blame = |base: &Path, flags: &[&str], path: &str| -> Result<Vec<u8>> {
            let command = [&["blame", "-s"][..], flags, &["HEAD", "--", path]].concat();
            let result = rgit_subprocess(base, &command)?;
            assert!(result.status.success(), "{result:?}");
            Ok(result.stdout)
        };
        // Match Git 2.56: `.git-blame-ignore-revs` is not loaded implicitly
        // unless `blame.ignoreRevsFile` or `--ignore-revs-file` selects it.
        assert_eq!(blame(&root.join("sub"), &[], "f")?, raw);
        git(root, &["add", ".git-blame-ignore-revs"])?;
        git(root, &["commit", "-qm", "default list"])?;
        git(root, &["clone", "--bare", "-q", ".", "bare.git"])?;
        assert_eq!(blame(&root.join("bare.git"), &[], "sub/f")?, raw);
        // Once configured via `blame.ignoreRevsFile`, the path resolves
        // relative to the worktree root even from a subdirectory, and
        // `--no-ignore-revs-file` clears it.
        git(
            root,
            &["config", "blame.ignoreRevsFile", ".git-blame-ignore-revs"],
        )?;
        assert_eq!(blame(&root.join("sub"), &[], "f")?, ignored);
        fs::write(root.join(".git-blame-ignore-revs"), "not an oid\n")?;
        assert!(!rgit(root, &["blame", "sub/f"])?.status.success());
        assert_eq!(blame(root, &["--no-ignore-revs-file"], "sub/f")?, raw);
        assert_eq!(
            blame(
                root,
                &[
                    "--ignore-revs-file",
                    "missing",
                    "--no-ignore-revs-file",
                    "--ignore-revs-file",
                    "empty"
                ],
                "sub/f"
            )?,
            raw
        );
        assert_eq!(
            blame(
                root,
                &["--ignore-revs-file", "", "--ignore-revs-file", "explicit"],
                "sub/f"
            )?,
            ignored
        );
        git(root, &["config", "blame.ignoreRevsFile", ""])?;
        assert_eq!(blame(root, &[], "sub/f")?, raw);
        git(
            root,
            &["config", "--add", "blame.ignoreRevsFile", "explicit"],
        )?;
        assert_eq!(blame(root, &[], "sub/f")?, ignored);
    }
    Ok(())
}

#[test]
fn hostname_matches_globs_without_using_environment() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q"])?;
    fs::write(root.join(".git/yes"), "[wave]\n value = selected\n")?;
    fs::write(root.join(".git/no"), "[wave]\n value = wrong\n")?;
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(root.join(".git/config"))?;
    writeln!(
        config,
        "[includeIf \"hostname:?*\"]\n path = yes\n[includeIf \"hostname:unlikely-hostname-[0-9]-wave-16\"]\n path = no"
    )?;
    let actual = crate::checkout_index_refs_geometric::native(root)
        .env("HOSTNAME", "unlikely-hostname-7-wave-16")
        .args(["config", "--includes", "--get-all", "wave.value"])
        .output()?;
    assert!(actual.status.success(), "{actual:?}");
    assert_eq!(actual.stdout, b"selected\n");
    let disabled = rgit(
        root,
        &["config", "--no-includes", "--get-all", "wave.value"],
    )?;
    assert_eq!(disabled.status.code(), Some(1));
    Ok(())
}

#[test]
fn tombstone_and_bounded_pages_survive_concurrent_writers() -> Result {
    for (backend, fold) in [
        ("files", None),
        ("reftable", Some("false")),
        ("reftable", Some("true")),
    ] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        if !git_command(root)
            .args([
                "init",
                "-q",
                "-b",
                "main",
                &format!("--ref-format={backend}"),
            ])
            .output()?
            .status
            .success()
        {
            eprintln!("SKIP: Git cannot initialize {backend}");
            continue;
        }
        if let Some(value) = fold {
            git(root, &["config", "core.ignoreCase", value])?;
        }
        git(root, &["commit", "--allow-empty", "-qm", "one"])?;
        let oid = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
        let oid = oid.trim();
        let mut child = git_command(root)
            .args(["update-ref", "--stdin"])
            .stdin(Stdio::piped())
            .spawn()?;
        {
            let mut input = child.stdin.take().ok_or("missing pipe")?;
            for i in 0..512 {
                writeln!(input, "create refs/heads/b{i:04} {oid}")?;
            }
        }
        assert!(child.wait()?.success());
        git(root, &["pack-refs", "--all"])?;
        let tables = root.join(".git/reftable");
        let list = tables.join("tables.list");
        let before = if backend == "reftable" {
            fs::read(&list)?
        } else {
            Vec::new()
        };
        let target = "refs/heads/b0050";
        git(root, &["reflog", "exists", target])?;
        let delete = rgit_subprocess(root, &["update-ref", "-d", target, oid])?;
        assert!(delete.status.success(), "{delete:?}");
        assert!(
            !git_command(root)
                .args(["reflog", "exists", target])
                .status()?
                .success()
        );
        if backend == "reftable" {
            let after = fs::read(&list)?;
            assert!(after.starts_with(&before));
            let delta = std::str::from_utf8(&after[before.len()..])?.trim();
            assert!(fs::metadata(tables.join(delta))?.len() < 1024);
        }
        for args in [
            &["for-each-ref", "--count=100"][..],
            &["for-each-ref", "--count=100", "--sort=-refname"],
            &["for-each-ref", "--count=20", "--exclude=refs/heads/b0*"],
        ] {
            assert_eq!(rgit(root, args)?.stdout, git(root, args)?.stdout);
        }
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for i in 0..4 {
                let gate = &barrier;
                scope.spawn(move || {
                    let name = format!("refs/heads/writer{i}");
                    gate.wait();
                    for args in [
                        vec!["update-ref", &name, oid],
                        vec!["update-ref", "-d", &name, oid],
                        vec!["update-ref", &name, oid],
                    ] {
                        let out = rgit_subprocess(root, &args);
                        assert!(out.as_ref().is_ok_and(|r| r.status.success()), "{out:?}");
                    }
                });
            }
        });
        assert_eq!(
            git(
                root,
                &["for-each-ref", "--format=%(refname)", "refs/heads/writer*"]
            )?
            .stdout
            .split(|&b| b == b'\n')
            .filter(|l| !l.is_empty())
            .count(),
            4
        );
        if fold == Some("true") {
            let manifest = fs::read(&list)?;
            for conflict in ["refs/heads/WRITER0", "refs/heads/WRITER0/child"] {
                let out = rgit_subprocess(root, &["update-ref", conflict, oid])?;
                assert!(!out.status.success(), "{conflict}: {out:?}");
                assert_eq!(fs::read(&list)?, manifest);
            }
        }
        assert!(rgit(root, &["update-ref", target, oid])?.status.success());
        assert_eq!(
            git(root, &["reflog", "show", "--format=%H", target])?.stdout,
            format!("{oid}\n").as_bytes()
        );
        git(root, &["refs", "verify"])?;
    }
    Ok(())
}
