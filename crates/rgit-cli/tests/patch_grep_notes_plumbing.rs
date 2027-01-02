//! Independent C Git and native filesystem oracles for patch exchange and plumbing.

#[allow(unused_imports)]
use crate::support;

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};
use support::{Result, git, git_command, same};

const FORMATS: [&str; 2] = ["sha1", "sha256"];

fn init(root: &Path, hash: &str, backend: &str) -> Result<bool> {
    let output = git_command(root)
        .args(["init", "-b", "main", "--object-format", hash])
        .arg(format!("--ref-format={backend}"))
        .output()?;
    if !output.status.success()
        && backend == "files"
        && String::from_utf8_lossy(&output.stderr).contains("unknown option")
    {
        git(root, &["init", "-b", "main", "--object-format", hash])?;
    } else if !output.status.success()
        && backend == "reftable"
        && std::env::var_os("CI").is_none()
        && String::from_utf8_lossy(&output.stderr).contains("unknown option")
    {
        eprintln!("SKIP {hash}/{backend}: C Git lacks reftable");
        return Ok(false);
    } else {
        assert!(output.status.success(), "{output:?}");
    }
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    Ok(true)
}

fn rgit_command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command
        .arg("-C")
        .arg(root)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .env_remove("GIT_NOTES_REF")
        .env_remove("RGIT_FAILPOINT");
    command
}

fn pipe(command: &mut Command, args: &[&str], bytes: &[u8], code: i32) -> Result<Output> {
    let mut child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("stdin must be piped")?
        .write_all(bytes)?;
    let output = child.wait_with_output()?;
    assert_eq!(
        output.status.code(),
        Some(code),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn rg(root: &Path, args: &[&str], bytes: &[u8], code: i32) -> Result<Vec<u8>> {
    Ok(pipe(&mut rgit_command(root), args, bytes, code)?.stdout)
}

fn rev(root: &Path, name: &str) -> Result<String> {
    Ok(String::from_utf8(git(root, &["rev-parse", name])?.stdout)?
        .trim_end()
        .into())
}

fn commit(root: &Path, message: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-m", message])?;
    Ok(())
}

#[test]
fn scripting_and_notes_match_c_git_across_backends() -> Result {
    for hash in FORMATS {
        for backend in ["files", "reftable"] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            if !init(root, hash, backend)? {
                continue;
            }
            fs::write(root.join("quoted file"), b"first\nsecond\n")?;
            #[cfg(unix)]
            fs::write(root.join("a\tb"), b"x")?;
            commit(root, "base")?;
            git(root, &["tag", "-a", "mark", "-m", "subject"])?;
            let head = rev(root, "HEAD")?;
            let mut batch =
                format!("HEAD\nHEAD^{{tree}}\nHEAD:quoted file\n{head}\nmissing\nmark\n")
                    .into_bytes();
            batch.extend(std::iter::repeat_n(b'0', head.len()));
            batch.push(b'\n');
            for mode in ["--batch", "--batch-check"] {
                assert_eq!(
                    rg(root, &["cat-file", mode], &batch, 0)?,
                    pipe(&mut git_command(root), &["cat-file", mode], &batch, 0)?.stdout
                );
            }
            for name in ["HEAD", "HEAD^{tree}", "HEAD:quoted file", "mark"] {
                same(root, &["cat-file", "-p", name])?;
            }
            let input = b"byte identity\n";
            assert_eq!(
                rg(root, &["hash-object", "-w", "--stdin"], input, 0)?,
                pipe(
                    &mut git_command(root),
                    &["hash-object", "--stdin"],
                    input,
                    0
                )?
                .stdout
            );
            for format in [false, true] {
                let tree = git(
                    root,
                    if format {
                        &["ls-tree", "-z", "HEAD"]
                    } else {
                        &["ls-tree", "HEAD"]
                    },
                )?
                .stdout;
                let args = if format {
                    &["mktree", "-z"][..]
                } else {
                    &["mktree"][..]
                };
                assert_eq!(
                    rg(root, args, &tree, 0)?,
                    pipe(&mut git_command(root), args, &tree, 0)?.stdout
                );
            }
            let args = [
                "commit-tree",
                "HEAD^{tree}",
                "-p",
                "HEAD",
                "-m",
                "first",
                "-m",
                "second",
            ];
            assert_eq!(
                rg(root, &args, b"", 0)?,
                pipe(&mut git_command(root), &args, b"", 0)?.stdout
            );
            let args = ["commit-tree", "HEAD^{tree}", "-p", "HEAD"];
            assert_eq!(
                rg(root, &args, b"stdin message", 0)?,
                pipe(&mut git_command(root), &args, b"stdin message", 0)?.stdout
            );
            same(
                root,
                &[
                    "for-each-ref",
                    "--count=3",
                    "--sort=-objectsize",
                    "--format=%(objecttype) %(refname:short) %(subject) %(committerdate:unix)%09%(authorname)",
                ],
            )?;

            rg(root, &["notes", "add", "-m", "first"], b"", 0)?;
            assert_eq!(git(root, &["notes", "show"])?.stdout, b"first\n");
            rg(root, &["notes", "add", "-m", "refuse"], b"", 1)?;
            git(root, &["notes", "append", "-m", "second"])?;
            rg(root, &["notes", "append", "-m", "third"], b"", 0)?;
            assert_eq!(
                git(root, &["notes", "show"])?.stdout,
                b"first\n\nsecond\n\nthird\n"
            );
            same(root, &["notes", "list"])?;
            rg(
                root,
                &["notes", "--ref", "audit", "add", "-m", "other ref"],
                b"",
                0,
            )?;
            assert_eq!(
                git(root, &["notes", "--ref", "audit", "show"])?.stdout,
                b"other ref\n"
            );
            rg(root, &["notes", "remove"], b"", 0)?;
            assert!(git(root, &["notes", "list"])?.stdout.is_empty());

            let batch = format!(
                "start\ncreate refs/heads/new {head}\nverify refs/heads/main {head}\nprepare\ncommit\n"
            );
            assert_eq!(
                rg(root, &["update-ref", "--stdin"], batch.as_bytes(), 0)?,
                b"start: ok\nprepare: ok\ncommit: ok\n"
            );
            assert_eq!(rev(root, "refs/heads/new")?, head);
            let batch =
                format!("create refs/heads/rejected {head}\ncreate refs/heads/new {head}\n");
            rg(root, &["update-ref", "--stdin"], batch.as_bytes(), 128)?;
            assert!(
                git(root, &["for-each-ref", "refs/heads/rejected"])?
                    .stdout
                    .is_empty()
            );
            let batch = format!("start\0create refs/heads/cancel\0{head}\0prepare\0abort\0");
            rg(root, &["update-ref", "--stdin", "-z"], batch.as_bytes(), 0)?;
            assert!(
                git(root, &["for-each-ref", "refs/heads/cancel"])?
                    .stdout
                    .is_empty()
            );
            if backend == "files" {
                git(root, &["pack-refs", "--all"])?;
            }
            rg(root, &["update-ref", "-d", "refs/heads/new", &head], b"", 0)?;
            assert!(
                git(root, &["for-each-ref", "refs/heads/new"])?
                    .stdout
                    .is_empty()
            );
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn grep_sources_and_output_match_c_git_across_storage_formats() -> Result {
    for hash in FORMATS {
        for backend in ["files", "reftable"] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            if !init(root, hash, backend)? {
                continue;
            }
            fs::create_dir(root.join("dir"))?;
            fs::write(
                root.join("dir/leaf"),
                b"alpha\nBETA\nabbbc\nabbbcZ\ninfix\nax",
            )?;
            fs::write(root.join("other"), b"other\nalpha\nbxx\n")?;
            fs::write(root.join("empty"), b"")?;
            fs::write(root.join(".gitignore"), b"ignored\n")?;
            fs::write(root.join("overlap"), b"x---\nab-BbA0b\na--b\n")?;
            commit(root, "base")?;
            git(root, &["tag", "base"])?;
            fs::write(root.join("untracked"), b"alpha\n")?;
            fs::write(root.join("ignored"), b"alpha\n")?;
            fs::write(
                root.join("other"),
                b"before\nalpha\nafter\ngap\nword alpha\n",
            )?;
            for args in [
                &["grep", "-in", "^b[a-z]*$"][..],
                &[
                    "grep", "-c", "-e", "^alpha$", "-e", "^ab*c$", "HEAD", "--", "dir",
                ],
                &["grep", "-lF", "alpha"],
                &["grep", "-n", "ab*[c]$"],
                &["grep", "-n", "ab*c*Z$"],
                &["grep", "-F", "unmatched"],
                &[
                    "grep",
                    "-nEw",
                    "(ab{2,4}c|alpha|b[a-z]+)",
                    "HEAD",
                    "base",
                    "--",
                    "dir/*",
                ],
                &["grep", "-nEi", "^(ALPHA|be(t|s)+a)$"],
                &["grep", "-nEw", "z*"],
                &["grep", "-nEw", "[a-b]+.", "--", "overlap"],
                &["grep", "-nw", "[a-b]*.", "--", "overlap"],
                &["grep", "-nFw", "-e", "--", "--", "overlap"],
                &["grep", "-v", "-e", "alpha", "-e", "ab*c"],
                &["grep", "-L", "alpha"],
                &["grep", "-n", "--heading", "--break", "-A1", "-B1", "alpha"],
                &["grep", "-n", "-C1", "alpha", "HEAD", "base", "--", "*"],
                &["grep", "--cached", "alpha"],
                &["grep", "--untracked", "alpha"],
                &["grep", "--no-index", "alpha"],
                &["grep", "-F", "alpha", "dir/*"],
            ] {
                same(root, args)?;
            }
            same(&root.join("dir"), &["grep", "-n", "alpha", "HEAD"])?;
            fs::write(root.join("dir/leaf"), b"alpha\n\0binary")?;
            for flag in ["-F", "-c", "-l", "-L"] {
                same(root, &["grep", flag, "alpha", "--", "dir"])?;
            }
            // A committed-tree search remains independent of removed worktree files.
            fs::remove_dir_all(root.join("dir"))?;
            same(root, &["grep", "-n", "alpha", "HEAD", "--", "dir"])?;
            rg(root, &["grep", "bad["], b"", 128)?;
            rg(root, &["grep", "-E", "(bad"], b"", 128)?;
        }
    }
    Ok(())
}

#[test]
#[cfg(unix)]
fn patch_round_trip_matches_c_git_tree_and_mail_metadata() -> Result {
    use std::os::unix::fs::{PermissionsExt, symlink};

    for hash in FORMATS {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        init(root, hash, "files")?;
        fs::write(root.join("rename from"), b"a\nb\nc\nd\ne\nf\ng\nh\ni\n")?;
        fs::write(root.join("delete"), b"old")?;
        fs::write(root.join("chmod"), b"mode\n")?;
        commit(root, "base")?;
        let base = rev(root, "HEAD")?;
        fs::rename(root.join("rename from"), root.join("rename to"))?;
        fs::write(root.join("rename to"), b"a\nb\nc\nd\ne\nf\ng\nh\nj\n")?;
        fs::set_permissions(root.join("chmod"), fs::Permissions::from_mode(0o755))?;
        symlink("rename to", root.join("link"))?;
        fs::write(root.join("empty"), b"")?;
        fs::remove_file(root.join("delete"))?;
        git(root, &["add", "-A"])?;
        let target = String::from_utf8(git(root, &["write-tree"])?.stdout)?;
        let diff = git(root, &["diff", "--cached", "-M"])?.stdout;
        git(root, &["commit", "-m", "Résumé patch", "-m", "mail body"])?;
        let mail = git(root, &["format-patch", "--stdout", "-1"])?.stdout;
        let ours = rg(root, &["format-patch", "--stdout", "-n1"], b"", 0)?;
        assert_eq!(
            ours,
            rg(root, &["format-patch", "--stdout", "-n1"], b"", 0)?
        );
        git(root, &["reset", "--hard", &base])?;
        let old_index = fs::read(root.join(".git/index"))?;
        assert_eq!(
            rg(root, &["apply", "--numstat"], &diff, 0)?,
            pipe(&mut git_command(root), &["apply", "--numstat"], &diff, 0)?.stdout
        );
        rg(root, &["apply", "--check", "--index"], &diff, 0)?;
        assert_eq!(fs::read(root.join(".git/index"))?, old_index);
        rg(root, &["apply", "--cached"], &diff, 0)?;
        assert_eq!(git(root, &["write-tree"])?.stdout, target.as_bytes());
        assert!(root.join("rename from").exists());
        git(root, &["reset", "--hard", &base])?;
        rg(root, &["apply", "--index"], &diff, 0)?;
        assert_eq!(git(root, &["write-tree"])?.stdout, target.as_bytes());
        assert_eq!(fs::read_link(root.join("link"))?, Path::new("rename to"));
        rg(root, &["apply", "-R", "--index"], &diff, 0)?;
        assert_eq!(
            git(root, &["rev-parse", "HEAD^{tree}"])?.stdout,
            git(root, &["write-tree"])?.stdout
        );
        pipe(&mut git_command(root), &["am"], &ours, 0)?;
        assert_eq!(rev(root, "HEAD^{tree}")?, target.trim());
        assert_eq!(
            git(root, &["log", "-1", "--format=%B"])?.stdout,
            "Résumé patch\n\nmail body\n\n".as_bytes()
        );
        git(root, &["reset", "--hard", &base])?;
        rg(root, &["am"], &mail, 0)?;
        assert_eq!(rev(root, "HEAD^{tree}")?, target.trim());
        assert_eq!(
            git(root, &["log", "-1", "--format=%B"])?.stdout,
            "Résumé patch\n\nmail body\n\n".as_bytes()
        );
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn apply_refuses_each_unsafe_path_without_publication() -> Result {
    for hash in FORMATS {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().join("repo");
        fs::create_dir(&root)?;
        init(&root, hash, "files")?;
        fs::write(root.join("tracked"), b"old\n")?;
        commit(&root, "base")?;
        let outside = fixture.path().join("outside");
        fs::create_dir(&outside)?;
        std::os::unix::fs::symlink(&outside, root.join("linked"))?;
        let before = fs::read(root.join(".git/index"))?;
        for name in [
            "../outside/escape",
            "linked/escape",
            ".git/escape",
            ".GiT/escape",
            "a/../escape",
            "/escape",
        ] {
            let patch = format!(
                "--- a/tracked\n+++ b/tracked\n@@ -1 +1 @@\n-old\n+changed\n--- /dev/null\n+++ b/{name}\n@@ -0,0 +1 @@\n+wrong\n"
            );
            rg(&root, &["apply", "--index"], patch.as_bytes(), 128)?;
            assert_eq!(fs::read(root.join("tracked"))?, b"old\n", "{name}");
            assert_eq!(fs::read(root.join(".git/index"))?, before, "{name}");
            assert!(!root.join(".git/rgit-apply").exists(), "{name}");
            assert_eq!(fs::read_dir(&outside)?.count(), 0, "{name}");
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn apply_and_am_preserve_foreign_journal_state() -> Result {
    for hash in FORMATS {
        for mailbox in [false, true] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, hash, "files")?;
            for message in ["ancestor", "old", "new"] {
                fs::write(root.join("tracked"), format!("{message}\n"))?;
                commit(root, message)?;
            }
            let foreign = rev(root, "HEAD~2")?;
            let (args, cut, input) = if mailbox {
                (
                    vec!["am"],
                    "am.commit-prepared",
                    git(root, &["format-patch", "-1", "--stdout"])?,
                )
            } else {
                (
                    vec!["apply", "--index"],
                    "apply.journal-published",
                    git(root, &["diff", "HEAD^", "HEAD"])?,
                )
            };
            git(root, &["reset", "--hard", "HEAD^"])?;
            pipe(
                rgit_command(root).env("RGIT_FAILPOINT", format!("{cut}:error")),
                &args,
                &input.stdout,
                128,
            )?;
            if mailbox {
                assert!(root.join(".git/rebase-apply/rgit-state").is_file());
                git(root, &["update-ref", "HEAD", &foreign])?;
                rg(root, &["am", "--continue"], b"", 128)?;
                assert_eq!(rev(root, "HEAD")?, foreign);
            } else {
                assert!(root.join(".git/rgit-apply").is_file());
                fs::write(root.join("tracked"), b"concurrent edit")?;
                rg(root, &["apply"], b"", 128)?;
                assert_eq!(fs::read(root.join("tracked"))?, b"concurrent edit");
            }
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn interrupted_apply_and_am_recover_from_each_publication_phase() -> Result {
    for hash in FORMATS {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        init(root, hash, "files")?;
        fs::write(root.join("one"), b"old one\n")?;
        fs::write(root.join("two"), b"old two\n")?;
        commit(root, "base")?;
        let old = rev(root, "HEAD")?;
        fs::write(root.join("one"), b"new one\n")?;
        fs::write(root.join("two"), b"new two\n")?;
        let patch = git(root, &["diff"])?.stdout;
        commit(root, "next")?;
        let new = rev(root, "HEAD^{tree}")?;
        let mail = git(root, &["format-patch", "-1", "--stdout"])?.stdout;
        for cut in [
            "apply.journal-published",
            "checkout.after-leaf",
            "apply.worktree-published",
            "apply.index-published",
        ] {
            git(root, &["reset", "--hard", &old])?;
            pipe(
                rgit_command(root).env("RGIT_FAILPOINT", format!("{cut}:error")),
                &["apply", "--index"],
                &patch,
                128,
            )?;
            assert!(root.join(".git/rgit-apply").is_file(), "{cut}");
            assert_eq!(rev(root, "HEAD")?, old, "{cut}");
            rg(root, &["apply"], b"", 0)?;
            assert_eq!(fs::read(root.join("one"))?, b"new one\n", "{cut}");
            assert_eq!(fs::read(root.join("two"))?, b"new two\n", "{cut}");
            assert_eq!(
                String::from_utf8(git(root, &["write-tree"])?.stdout)?.trim(),
                new,
                "{cut}"
            );
            assert!(!root.join(".git/rgit-apply").exists(), "{cut}");
        }
        for cut in [
            "am.commit-prepared",
            "checkout.after-leaf",
            "apply.index-published",
            "am.commit-published",
        ] {
            git(root, &["reset", "--hard", &old])?;
            pipe(
                rgit_command(root).env("RGIT_FAILPOINT", format!("{cut}:error")),
                &["am"],
                &mail,
                128,
            )?;
            assert!(root.join(".git/rebase-apply/rgit-state").is_file(), "{cut}");
            rg(root, &["am", "--continue"], b"", 0)?;
            assert_eq!(rev(root, "HEAD^{tree}")?, new, "{cut}");
            assert_eq!(rev(root, "HEAD^")?, old, "{cut}");
            assert!(!root.join(".git/rebase-apply").exists(), "{cut}");
        }
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

fn parse_apfs_result_codes(evidence: &str) -> Result<Vec<&str>> {
    evidence
        .lines()
        .filter(|line| line.starts_with("RESULT"))
        .map(|line| {
            match line
                .strip_prefix("RESULT ")
                .and_then(|rest| rest.split_once(' '))
            {
                Some((code, stderr_hex))
                    if !code.is_empty()
                        && stderr_hex.len().is_multiple_of(2)
                        && stderr_hex.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
                {
                    Ok(code)
                }
                _ => Err(format!("malformed RESULT line `{line}` in:\n{evidence}").into()),
            }
        })
        .collect()
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_apply_and_am_refuse_stale_mapped_preimages() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for hash in FORMATS {
        for phase in ["live", "final-unmap"] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, hash, "files")?;
            let old_bytes = vec![b'A'; 8192];
            fs::write(root.join("mapped"), &old_bytes)?;
            commit(root, "base")?;
            let head = rev(root, "HEAD")?;
            fs::write(root.join("mapped"), vec![b'B'; 8192])?;
            fs::write(root.join(".git/input.patch"), git(root, &["diff"])?.stdout)?;
            commit(root, "changed")?;
            fs::write(
                root.join(".git/input.mbox"),
                git(root, &["format-patch", "-1", "--stdout"])?.stdout,
            )?;
            git(root, &["reset", "--hard", &head])?;
            let index = fs::read(root.join(".git/index"))?;
            let output = Command::new("python3")
                .arg(&helper)
                .arg(root)
                .arg(phase)
                .arg("::command::")
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(root)
                .args(["apply", "--index", ".git/input.patch"])
                .arg("::command::")
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(root)
                .args(["am", ".git/input.mbox"])
                .output()?;
            assert!(output.status.success(), "{output:?}");
            let evidence = String::from_utf8(output.stdout)?;
            if evidence.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                eprintln!("{evidence}");
                continue;
            }
            assert!(evidence.contains("STATUS PASS APFS"), "{evidence}");
            // A dirty preimage is a patch failure for apply --index and fatal for am.
            let codes = parse_apfs_result_codes(&evidence)?;
            assert_eq!(codes, ["1", "128"], "{evidence}");
            assert_eq!(
                fs::read(root.join("mapped"))?,
                old_bytes.iter().map(|byte| byte ^ 1).collect::<Vec<_>>()
            );
            assert_eq!(fs::read(root.join(".git/index"))?, index);
            assert_eq!(rev(root, "HEAD")?, head);
            assert!(!root.join(".git/rebase-apply").exists());
            eprintln!("PASS native APFS apply and am {hash} {phase}");
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[test]
fn native_apfs_apply_and_am_refuse_stale_mapped_preimages() {
    eprintln!("SKIP apply and am live/final-unmap requires native APFS");
}

#[test]
fn apfs_result_parser_extracts_codes_and_rejects_malformed_lines() -> Result {
    let valid = "\
STATUS PASS APFS live; closed mapper FD; independent bytes verified
STAT mtime_ns 1 1 ctime_ns 1 1
RESULT 1 657272
RESULT 128 
";
    assert_eq!(parse_apfs_result_codes(valid)?, ["1", "128"]);

    for malformed in [
        "RESULT 1\nRESULT 128 \n",
        "RESULT 1 657272\nRESULT 128\n",
        "RESULT 1 657272\nRESULT 128 \nRESULT truncated\n",
        "RESULT 1 657272\nRESULT 128 \nRESULT\n",
        "RESULT 1 657272\nRESULT 128 \nRESULT\t1 657272\n",
        "RESULT 1 zz\nRESULT 128 \n",
        "RESULT 1 657272\nRESULT 128 f\n",
        "RESULT 1 657272 extra\nRESULT 128 \n",
        "RESULT \n",
        "RESULT  657272\n",
    ] {
        assert!(
            parse_apfs_result_codes(malformed).is_err(),
            "expected malformed RESULT rejection for {malformed:?}"
        );
    }
    Ok(())
}

// upstream=t4151
#[test]
fn am_abort_skip_and_manual_resolution_handle_a_stopped_series() -> Result {
    for hash in FORMATS {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        init(root, hash, "files")?;
        fs::write(
            root.join("conflict"),
            b"base context
",
        )?;
        commit(root, "base")?;
        let base = rev(root, "HEAD")?;
        fs::write(
            root.join("first"),
            b"mail one
",
        )?;
        commit(root, "patch one")?;
        fs::write(
            root.join("conflict"),
            b"mail replaced the context
",
        )?;
        commit(root, "patch two")?;
        let mailbox = git(root, &["format-patch", "--stdout", "HEAD~2..HEAD"])?.stdout;
        git(root, &["reset", "--hard", &base])?;
        fs::write(
            root.join("conflict"),
            b"different base context
",
        )?;
        commit(root, "diverged")?;
        let diverged = rev(root, "HEAD")?;

        rg(root, &["am"], &mailbox, 128)?;
        assert!(root.join("first").exists());
        assert_eq!(rev(root, "HEAD^")?, diverged);
        let session = root.join(".git/rebase-apply");
        fs::write(session.join(".guard-rgit-state"), b"")?;
        let temp = session.join(".tmp-123-4-abc");
        fs::write(&temp, b"partial")?;
        let owner = fs::File::open(&temp)?;
        owner.try_lock()?;
        rg(root, &["am", "--abort"], b"", 128)?;
        assert!(session.join("rgit-state").is_file());
        owner.unlock()?;
        drop(owner);
        assert_eq!(fs::read(&temp)?, b"partial");
        rg(root, &["am", "--abort"], b"", 0)?;
        assert!(!session.exists());
        for entry in fs::read_dir(root.join(".git"))? {
            assert!(
                !entry?
                    .file_name()
                    .to_string_lossy()
                    .starts_with("rgit-am-finished-")
            );
        }
        assert_eq!(rev(root, "HEAD")?, diverged);
        assert!(!root.join("first").exists());
        assert_eq!(
            fs::read(root.join("conflict"))?,
            b"different base context
"
        );

        rg(root, &["am"], &mailbox, 128)?;
        let first = rev(root, "HEAD")?;
        rg(root, &["am", "--skip"], b"", 0)?;
        assert_eq!(rev(root, "HEAD")?, first);
        assert_eq!(rev(root, "HEAD^")?, diverged);
        assert!(!root.join(".git/rebase-apply").exists());

        git(root, &["reset", "--hard", &diverged])?;
        rg(root, &["am"], &mailbox, 128)?;
        fs::write(
            root.join("conflict"),
            b"manual resolution
",
        )?;
        rg(root, &["add", "conflict"], b"", 0)?;
        rg(root, &["am", "--continue"], b"", 0)?;
        assert_eq!(
            git(root, &["show", "HEAD:conflict"])?.stdout,
            b"manual resolution
"
        );
        assert_eq!(
            git(root, &["log", "-1", "--format=%s"])?.stdout,
            b"patch two
"
        );
        assert_eq!(rev(root, "HEAD~2")?, diverged);
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn ref_prepare_holds_foreign_writers_and_verify_preserves_storage() -> Result {
    use std::io::{BufRead, BufReader};

    for hash in FORMATS {
        for backend in ["files", "reftable"] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            if !init(root, hash, backend)? {
                continue;
            }
            fs::write(root.join("tracked"), b"old")?;
            commit(root, "base")?;
            let id = rev(root, "HEAD")?;
            let list = root.join(".git/reftable/tables.list");
            let before = if backend == "reftable" {
                Some(fs::read(&list)?)
            } else {
                None
            };
            rg(
                root,
                &["update-ref", "--stdin"],
                format!("verify refs/heads/main {id}\nverify refs/heads/absent\n").as_bytes(),
                0,
            )?;
            if let Some(before) = before {
                assert_eq!(fs::read(list)?, before, "verify wrote to {backend}/{hash}");
            }

            let mut child = rgit_command(root)
                .args(["update-ref", "--stdin"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            let mut input = child.stdin.take().ok_or("transaction stdin")?;
            let mut output = BufReader::new(child.stdout.take().ok_or("transaction stdout")?);
            write!(input, "start\ncreate refs/heads/race {id}\nprepare\n")?;
            let mut response = String::new();
            output.read_line(&mut response)?;
            output.read_line(&mut response)?;
            assert_eq!(response, "start: ok\nprepare: ok\n");
            assert!(
                !git_command(root)
                    .args(["update-ref", "refs/heads/race", &id])
                    .output()?
                    .status
                    .success(),
                "foreign writer bypassed the prepared {backend}/{hash} lock"
            );
            assert!(
                git(root, &["for-each-ref", "refs/heads/race"])?
                    .stdout
                    .is_empty()
            );
            writeln!(input, "commit")?;
            drop(input);
            assert!(child.wait()?.success());
            assert_eq!(rev(root, "refs/heads/race")?, id);

            let bad = format!("create refs/heads/new {id}\ncreate refs/heads/race/sub {id}\n");
            rg(root, &["update-ref", "--stdin"], bad.as_bytes(), 128)?;
            assert!(
                git(root, &["for-each-ref", "refs/heads/new"])?
                    .stdout
                    .is_empty()
            );
            git(root, &["reflog", "exists", "refs/heads/race"])?;
            rg(root, &["update-ref", "-d", "refs/heads/race"], b"", 0)?;
            assert!(
                !git_command(root)
                    .args(["reflog", "exists", "refs/heads/race"])
                    .output()?
                    .status
                    .success()
            );
        }
    }
    Ok(())
}

#[cfg(all(unix, debug_assertions))]
#[test]
fn process_abort_recovers_apply_without_removing_a_foreign_index_lock() -> Result {
    use std::os::unix::process::ExitStatusExt;

    for hash in FORMATS {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        init(root, hash, "files")?;
        fs::write(root.join("tracked"), b"before\n")?;
        commit(root, "base")?;
        fs::write(root.join("tracked"), b"after\n")?;
        fs::write(root.join(".git/input.patch"), git(root, &["diff"])?.stdout)?;
        git(root, &["reset", "--hard", "HEAD"])?;
        let crash = rgit_command(root)
            .args(["apply", "--index", ".git/input.patch"])
            .env("RGIT_FAILPOINT", "checkout.after-leaf")
            .output()?;
        assert_eq!(crash.status.signal(), Some(6), "{hash}: {crash:?}");
        assert!(root.join(".git/rgit-apply").is_file());
        assert_eq!(fs::read(root.join("tracked"))?, b"after\n");
        assert_eq!(git(root, &["show", ":tracked"])?.stdout, b"before\n");
        // Only the fixture operator knows that the previous writer exited.
        assert!(!root.join(".git/rgit-apply-operation.lock").exists());
        fs::remove_file(root.join(".git/index.lock"))?;
        let lock = root.join(".git/index.lock");
        fs::write(&lock, b"foreign writer")?;
        rg(root, &["apply"], b"", 128)?;
        assert_eq!(fs::read(&lock)?, b"foreign writer");
        fs::remove_file(&lock)?;
        rg(root, &["apply"], b"", 0)?;
        assert_eq!(git(root, &["show", ":tracked"])?.stdout, b"after\n");
        assert!(!root.join(".git/rgit-apply").exists());
    }
    Ok(())
}
