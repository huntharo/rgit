//! PWR-602. Independent C Git fixtures and ADR-0003 publication oracles.
#![forbid(unsafe_code)]

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use crate::{
    lifecycle_support::{observe, proc::snapshot},
    support::{Result, git, git_command, rgit, same},
};

fn matrix(case: impl Fn(&Path, &str, &str) -> Result) -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let init = git_command(root)
                .args(["init", "-q", "-b", "main", "--object-format", hash])
                .arg(format!("--ref-format={refs}"))
                .output()?;
            if !init.status.success() && refs == "reftable" && std::env::var_os("CI").is_none() {
                eprintln!("SKIP {hash}/{refs}: {init:?}");
                continue;
            }
            assert!(init.status.success(), "{init:?}");
            case(root, hash, refs)?;
        }
    }
    Ok(())
}

fn ok(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = rgit(root, args)?;
    assert!(output.status.success(), "{args:?}: {output:?}");
    Ok(output.stdout)
}

fn commit(root: &Path, file: &str, bytes: &[u8], message: &str) -> Result {
    fs::write(root.join(file), bytes)?;
    git(root, &["add", "--", file])?;
    git(root, &["commit", "-qm", message])?;
    Ok(())
}

fn id(root: &Path, revision: &str) -> Result<String> {
    observe::resolve(root, revision)?.ok_or_else(|| format!("missing {revision}").into())
}

fn history(root: &Path) -> Result {
    fs::write(root.join("stable"), b"unchanged\n")?;
    git(root, &["add", "stable"])?;
    commit(root, "mapped", &[b'A'; 8192], "base")?;
    git(root, &["tag", "base"])?;
    fs::write(root.join("added"), b"new\n")?;
    git(root, &["add", "added"])?;
    commit(root, "mapped", &[b'Z'; 8192], "tip")?;
    git(root, &["tag", "tip"])?;
    git(root, &["reset", "-q", "--hard", "base"])?;
    Ok(())
}

// upstream=t7112
#[test]
fn keep_preserves_unrelated_edits() -> Result {
    matrix(|root, _, _| {
        history(root)?;
        fs::write(root.join("stable"), b"staged\n")?;
        git(root, &["add", "stable"])?;
        fs::write(root.join("stable"), b"local\n")?;
        git(root, &["reset", "--keep", "tip"])?;
        let expected = observe::index(root)?;
        let local = fs::read(root.join("stable"))?;
        git(root, &["reset", "--hard", "base"])?;
        fs::write(root.join("stable"), b"staged\n")?;
        git(root, &["add", "stable"])?;
        fs::write(root.join("stable"), b"local\n")?;
        ok(root, &["reset", "--keep", "tip"])?;
        assert_eq!(observe::index(root)?, expected);
        assert_eq!(fs::read(root.join("stable"))?, local);
        assert_eq!(fs::read(root.join("mapped"))?, [b'Z'; 8192]);
        assert_eq!(fs::read(root.join("added"))?, b"new\n");
        assert_eq!(id(root, "HEAD")?, id(root, "tip")?);
        assert_eq!(id(root, "ORIG_HEAD")?, id(root, "base")?);
        ok(root, &["reset", "--keep", "base"])?;
        assert!(!root.join("added").exists());
        assert_eq!(fs::read(root.join("stable"))?, b"local\n");
        git(root, &["fsck", "--strict"])?;
        Ok(())
    })
}

fn refuse_keep(root: &Path) -> Result {
    let before = snapshot(root)?;
    let output = rgit(root, &["reset", "--keep", "tip"])?;
    assert_eq!(output.status.code(), Some(128), "{output:?}");
    assert_eq!(snapshot(root)?, before);
    Ok(())
}

#[test]
fn keep_refuses_overlap_before_writes() -> Result {
    matrix(|root, _, _| {
        history(root)?;
        git(root, &["config", "core.splitIndex", "true"])?;
        fs::write(root.join("added"), b"new\n")?;
        refuse_keep(root)?;
        fs::remove_file(root.join("added"))?;
        fs::write(root.join("mapped"), b"dirty")?;
        refuse_keep(root)?;
        git(root, &["add", "mapped"])?;
        fs::write(root.join("mapped"), [b'A'; 8192])?;
        refuse_keep(root)?;
        git(root, &["reset", "--hard", "base"])?;
        fs::remove_file(root.join("mapped"))?;
        refuse_keep(root)?;
        git(root, &["reset", "--hard", "base"])?;
        git(root, &["update-index", "--no-split-index"])?;
        git(root, &["config", "core.splitIndex", "false"])?;
        fs::write(root.join(".git/index.lock"), b"foreign")?;
        refuse_keep(root)
    })
}

fn modules(root: &Path, hash: &str) -> Result {
    let nested = root.join("module");
    fs::create_dir(&nested)?;
    git(&nested, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["commit", "--allow-empty", "-qm", "empty"])?;
    git(root, &["tag", "empty"])?;
    for (name, data) in [("base", b"one"), ("tip", b"two")] {
        commit(&nested, "inside", data, name)?;
        let link = format!("160000,{},module", id(&nested, "HEAD")?);
        git(root, &["update-index", "--add", "--cacheinfo", &link])?;
        commit(root, "mapped", data, name)?;
        git(root, &["tag", name])?;
    }
    fs::write(nested.join("inside"), b"local module change")?;
    fs::write(nested.join("untracked"), b"private")?;
    Ok(())
}

#[test]
fn reset_gitlinks_leave_nested_repositories_intact() -> Result {
    matrix(|root, hash, _| {
        modules(root, hash)?;
        let nested = root.join("module");
        let before = snapshot(&nested)?;
        for mode in ["--keep", "--hard"] {
            for target in ["base", "empty", "tip"] {
                let old = id(root, "HEAD")?;
                // rgit encodes zeroed stat fields. Refresh the oracle's
                // view before asking Git to enforce its stat-based guard.
                git(root, &["update-index", "--ignore-submodules", "--refresh"])?;
                git(root, &["reset", mode, target])?;
                let expected = observe::index(root)?;
                git(root, &["reset", "--hard", &old])?;
                ok(root, &["reset", mode, target])?;
                assert_eq!(observe::index(root)?, expected);
                assert_eq!(id(root, "HEAD")?, id(root, target)?);
                assert_eq!(snapshot(&nested)?, before);
            }
        }
        fs::rename(&nested, root.join("saved"))?;
        ok(root, &["reset", "--hard", "base"])?;
        assert!(nested.is_dir());
        ok(root, &["reset", "--keep", "empty"])?;
        assert!(!nested.exists());
        git(root, &["fsck", "--strict"])?;
        Ok(())
    })
}

#[cfg(debug_assertions)]
#[test]
fn reset_recovers_at_publication_cuts() -> Result {
    use crate::lifecycle_support::crash;
    matrix(|root, hash, _| {
        modules(root, hash)?;
        let nested = root.join("module");
        let before = snapshot(&nested)?;
        let old = observe::tree(root, "tip")?;
        let new = observe::tree(root, "base")?;
        for mode in ["--keep", "--hard"] {
            for cut in [
                "reset.before-worktree",
                "checkout.after-leaf",
                "reset.after-worktree",
                "reset.after-index",
            ] {
                git(root, &["reset", "--hard", "tip"])?;
                let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
                command.arg("-C").arg(root).args(["reset", mode, "base"]);
                crash::with_failpoint(&mut command, cut);
                let output = crate::lifecycle_support::proc::run(&mut command)?;
                crash::expect_abort(&output, cut)?;
                assert_eq!(id(root, "HEAD")?, id(root, "tip")?);
                assert_eq!(
                    fs::read(root.join("mapped"))?,
                    if cut == "reset.before-worktree" {
                        b"two"
                    } else {
                        b"one"
                    }
                );
                assert_eq!(
                    &observe::index(root)?,
                    if cut == "reset.after-index" {
                        &new
                    } else {
                        &old
                    }
                );
                assert_eq!(snapshot(&nested)?, before);
                git(root, &["fsck", "--strict"])?;
                let locks = observe::locks(&root.join(".git"))?;
                assert!(!locks.is_empty());
                assert!(!rgit(root, &["reset", "--hard", "base"])?.status.success());
                assert_eq!(observe::locks(&root.join(".git"))?, locks);
                for lock in locks {
                    fs::remove_file(lock)?;
                }
                ok(root, &["reset", "--hard", "base"])?;
                assert_eq!(observe::index(root)?, new);
                assert_eq!(id(root, "HEAD")?, id(root, "base")?);
                assert_eq!(snapshot(&nested)?, before);
                git(root, &["fsck", "--strict"])?;
            }
        }
        Ok(())
    })
}

#[test]
fn native_apfs_keep_refuses_mapped_edits() -> Result {
    if !cfg!(target_os = "macos") {
        eprintln!("SKIP live/final-unmap requires native APFS");
        return Ok(());
    }
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    matrix(|root, hash, refs| {
        history(root)?;
        for phase in ["live", "final-unmap"] {
            // Force a fresh inode even if APFS kept the previous stat tuple.
            fs::remove_file(root.join("mapped"))?;
            git(root, &["reset", "--hard", "base"])?;
            let mut expected = snapshot(root)?;
            let output = Command::new("python3")
                .arg(&helper)
                .arg(root)
                .arg(phase)
                .arg("::command::")
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(root)
                .args(["reset", "--keep", "tip"])
                .output()?;
            assert!(output.status.success(), "{output:?}");
            let evidence = String::from_utf8(output.stdout)?;
            if evidence.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                eprintln!("{evidence}");
                continue;
            }
            assert!(
                evidence.contains("STATUS PASS APFS") && evidence.contains("RESULT 128 "),
                "{evidence}"
            );
            let Some(crate::lifecycle_support::proc::Snap::File { bytes, .. }) =
                expected.get_mut(Path::new("mapped"))
            else {
                return Err("missing mapped".into());
            };
            bytes.fill(b'A' ^ 1);
            assert_eq!(snapshot(root)?, expected);
            eprintln!("PASS native APFS {hash} {refs} {phase}");
        }
        Ok(())
    })
}

// upstream=t8002
#[test]
fn blame_range_stops_at_excluded_ancestry() -> Result {
    matrix(|root, _, _| {
        commit(root, "file", b"old\n", "root")?;
        commit(root, "file", b"old\ncommon\n", "common")?;
        git(root, &["branch", "fork"])?;
        commit(root, "file", b"old\ncommon\nlast\n", "last")?;
        git(root, &["branch", "tip"])?;
        git(root, &["checkout", "-q", "fork"])?;
        commit(root, "file", b"side\ncommon\n", "side")?;
        git(root, &["repack", "-ad"])?;
        for range in ["tip~1..tip", "fork..tip", "tip..tip", "HEAD~1..HEAD"] {
            for mode in ["-s", "--porcelain", "--line-porcelain", "--root"] {
                same(root, &["blame", mode, range, "--", "file"])?;
            }
        }
        Ok(())
    })
}

// upstream=t8004
#[test]
fn blame_unmerged_attributes_both_sides_and_markers() -> Result {
    matrix(|root, _, _| {
        commit(root, "file", b"common\noriginal\nend\n", "base")?;
        git(root, &["branch", "side"])?;
        commit(root, "file", b"common\nours\nend\n", "ours")?;
        git(root, &["checkout", "-q", "side"])?;
        commit(root, "file", b"common\ntheirs\nend\n", "theirs")?;
        git(root, &["checkout", "-q", "main"])?;
        let merge = git_command(root).args(["merge", "side"]).output()?;
        assert_eq!(merge.status.code(), Some(1), "{merge:?}");
        let mut bytes = fs::read(root.join("file"))?;
        bytes.extend_from_slice(b"local\n");
        fs::write(root.join("file"), bytes)?;
        let before = snapshot(root)?;
        let args = ["blame", "--line-porcelain", "--", "file"];
        let actual = String::from_utf8(ok(root, &args)?)?;
        let expected = String::from_utf8(git(root, &args)?.stdout)?;
        // The synthetic origin uses the process clock and local timezone.
        let stable = |text: &str| {
            text.lines()
                .filter(|line| {
                    ![
                        "author-time ",
                        "committer-time ",
                        "author-tz ",
                        "committer-tz ",
                    ]
                    .iter()
                    .any(|p| line.starts_with(p))
                })
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        assert_eq!(stable(&actual), stable(&expected));
        for rev in ["HEAD", "side"] {
            assert!(actual.contains(&id(root, rev)?));
        }
        assert_eq!(actual.matches("author Not Committed Yet").count(), 4);
        assert_eq!(snapshot(root)?, before);
        same(root, &["blame", "--porcelain", "HEAD", "--", "file"])?;
        Ok(())
    })
}

// upstream=t8010
fn filter_fixture(root: &Path) -> Result<String> {
    commit(root, "file.txt", b"$Id$\nhello\n", "raw")?;
    fs::write(
        root.join(".gitattributes"),
        b"*.txt text eol=crlf ident\n*.wide working-tree-encoding=UTF-16LE text eol=lf\n",
    )?;
    git(root, &["add", ".gitattributes"])?;
    id(root, "HEAD:file.txt")
}

#[test]
fn cat_file_checkout_conversions_match_git() -> Result {
    matrix(|root, _, _| {
        let oid = filter_fixture(root)?;
        for input in [&oid[..], "HEAD:file.txt"] {
            for path in ["--path=file.txt", "--path=space name.wide", "--path=binary"] {
                same(root, &["cat-file", "--filters", path, input])?;
            }
        }
        same(root, &["cat-file", "--filters", "HEAD:file.txt"])?;
        fs::remove_file(root.join(".gitattributes"))?;
        same(root, &["cat-file", "--filters", "HEAD:file.txt"])?;
        assert!(
            !rgit(root, &["cat-file", "--filters", &oid])?
                .status
                .success()
        );
        assert!(
            !rgit(root, &["cat-file", "--filters", "--path=../outside", &oid])?
                .status
                .success()
        );
        Ok(())
    })
}

fn batch(cmd: &mut Command, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut child = cmd
        .args(args)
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

#[test]
fn filtered_batch_preserves_stored_sizes_and_rest() -> Result {
    matrix(|root, _, _| {
        let oid = filter_fixture(root)?;
        for mode in ["--batch", "--batch-check", "--batch=%(objectsize) %(rest)"] {
            let input = format!("{oid} file.txt\n{oid} space name.wide\nmissing file.txt\n");
            let args = ["cat-file", "--filters", mode];
            let expected = batch(&mut git_command(root), &args, input.as_bytes())?;
            assert!(expected.status.success(), "{expected:?}");
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
            cmd.arg("-C").arg(root);
            let actual = batch(&mut cmd, &args, input.as_bytes())?;
            assert!(actual.status.success(), "{actual:?}");
            assert_eq!(actual.stdout, expected.stdout, "{args:?}");
        }
        Ok(())
    })
}

#[test]
fn filtered_blob_respects_driver_trust() -> Result {
    matrix(|root, _, _| {
        let oid = filter_fixture(root)?;
        fs::write(
            root.join(".gitattributes"),
            b"*.txt text eol=crlf filter=sample\n",
        )?;
        fs::write(
            root.join("driver.py"),
            b"import sys\n\
              open('launched','wb').close()\n\
              sys.stdout.buffer.write(sys.argv[1].encode()+b':'+sys.stdin.buffer.read().upper())\n",
        )?;
        let driver = if cfg!(windows) {
            "python driver.py %f"
        } else {
            "python3 driver.py %f"
        };
        git(root, &["config", "filter.sample.smudge", driver])?;
        git(root, &["config", "filter.sample.required", "true"])?;
        let args = ["cat-file", "--filters", "--path=space name.txt", &oid];
        let expected = git(root, &args)?.stdout;
        fs::remove_file(root.join("launched"))?;
        assert_eq!(ok(root, &args)?, expected);
        fs::remove_file(root.join("launched"))?;
        git(root, &["config", "safe.directory", "*"])?;
        let gitdir = root.join("separate");
        fs::rename(root.join(".git"), &gitdir)?;
        fs::write(root.join(".git"), format!("gitdir: {}\n", gitdir.display()))?;
        let blocked = rgit(root, &args)?;
        assert_eq!(blocked.status.code(), Some(128), "{blocked:?}");
        assert!(
            String::from_utf8_lossy(&blocked.stderr).contains("untrusted repository"),
            "{blocked:?}"
        );
        assert!(!root.join("launched").exists());
        Ok(())
    })
}
