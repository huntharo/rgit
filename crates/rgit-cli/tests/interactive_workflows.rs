//! Black-box comparisons and recovery checks for interactive workflows.

#[allow(dead_code)]
mod lifecycle_support;

use std::{
    fs,
    io::Write,
    process::{Command, Output, Stdio},
};

use lifecycle_support::proc::{DEADLINE, Result, describe, finish, identity, isolate, run_within};

const RGIT: &str = env!("CARGO_BIN_EXE_rgit");
const BEFORE: &[u8] = b"one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\n";
const AFTER: &[u8] = b"one\nTWO\nthree\nfour\nfive\nsix\nseven\nEIGHT\nnine\n";
const HALF: &[u8] = b"one\nTWO\nthree\nfour\nfive\nsix\nseven\neight\nnine\n";

struct Repo {
    dir: tempfile::TempDir,
}

impl Repo {
    fn new(hash: &str, refs: &str) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        fs::create_dir(dir.path().join("repo"))?;
        let fixture = Self { dir };
        fixture.git(&[
            "init",
            "-qb",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            refs,
        ])?;
        fixture.write("tracked", BEFORE)?;
        fixture.git(&["add", "tracked"])?;
        fixture.git(&["commit", "-qm", "base"])?;
        Ok(fixture)
    }

    fn root(&self) -> std::path::PathBuf {
        self.dir.path().join("repo")
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        isolate(&mut command, self.dir.path());
        identity(&mut command, 1_700_000_000);
        command
            .current_dir(self.root())
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env("GIT_EDITOR", ":")
            .env("GIT_SEQUENCE_EDITOR", ":")
            .env("TERM", "dumb");
        command
    }

    fn git(&self, args: &[&str]) -> Result<Output> {
        checked(self.command("git").args(args))
    }

    fn rgit(&self, args: &[&str]) -> Result<Output> {
        checked(self.command(RGIT).args(args))
    }

    fn write(&self, name: &str, value: &[u8]) -> Result {
        fs::write(self.root().join(name), value)?;
        Ok(())
    }

    #[cfg(unix)]
    fn script(&self, name: &str, body: &str) -> Result<std::path::PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        let path = self.dir.path().join(name);
        fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n"))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(path)
    }
}

fn checked(command: &mut Command) -> Result<Output> {
    let output = run_within(command, DEADLINE)?;
    assert!(
        output.status.success(),
        "{command:?}: {}",
        describe(&output)
    );
    Ok(output)
}

fn input(command: &mut Command, bytes: &[u8]) -> Result<Output> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("child stdin unavailable")?
        .write_all(bytes)?;
    finish(child, DEADLINE)
}

#[test]
fn interactive_patch_matches_git_across_storage_formats() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let c = Repo::new(hash, refs)?;
            let r = Repo::new(hash, refs)?;
            for (fixture, tool) in [(&c, "git"), (&r, RGIT)] {
                fixture.write("tracked", AFTER)?;
                for (args, answers, staged, worktree) in [
                    (
                        &["add", "-p", "--", "tracked"][..],
                        b"s\ny\nn\n".as_slice(),
                        HALF,
                        AFTER,
                    ),
                    (
                        &["restore", "-p", "--", "tracked"][..],
                        b"y\n".as_slice(),
                        HALF,
                        HALF,
                    ),
                    (
                        &["reset", "-p", "--", "tracked"][..],
                        b"y\n".as_slice(),
                        BEFORE,
                        HALF,
                    ),
                    (
                        &["checkout", "-p", "--", "tracked"][..],
                        b"y\n".as_slice(),
                        BEFORE,
                        BEFORE,
                    ),
                ] {
                    let output = input(fixture.command(tool).args(args), answers)?;
                    assert!(
                        output.status.success(),
                        "{tool} {args:?}: {}",
                        describe(&output)
                    );
                    assert_eq!(
                        fixture.git(&["show", ":tracked"])?.stdout,
                        staged,
                        "{tool} {args:?}"
                    );
                    assert_eq!(fs::read(fixture.root().join("tracked"))?, worktree);
                }
                fixture.git(&["fsck", "--strict"])?;
            }
        }
    }
    Ok(())
}

#[test]
fn interactive_text_patches_compose_with_conversion_and_binary_apply() -> Result {
    let utf16 = |text: &str| {
        text.encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>()
    };
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let repo = Repo::new(hash, refs)?;
            repo.git(&["config", "diff.algorithm", "histogram"])?;
            repo.write(
                ".gitattributes",
                b"text-crlf text eol=crlf\ntext-wide text eol=lf working-tree-encoding=UTF-16LE\n",
            )?;
            repo.write("text-crlf", b"old\r\n")?;
            repo.write("text-wide", &utf16("old\n"))?;
            repo.write("binary", b"\0old binary\n")?;
            repo.git(&["add", "."])?;
            repo.git(&["commit", "-qm", "converted baseline"])?;
            repo.write("text-crlf", b"edited\r\n")?;
            repo.write("text-wide", &utf16("edited\n"))?;
            repo.write("binary", b"\0new binary\n")?;

            let selection = input(repo.command(RGIT).args(["add", "-p"]), b"a\na\n")?;
            assert!(selection.status.success(), "{}", describe(&selection));
            assert_eq!(repo.git(&["show", ":text-crlf"])?.stdout, b"edited\n");
            assert_eq!(repo.git(&["show", ":text-wide"])?.stdout, b"edited\n");
            assert_eq!(repo.git(&["show", ":binary"])?.stdout, b"\0old binary\n");

            let binary = repo.git(&["diff", "--binary", "--", "binary"])?.stdout;
            let applied = input(repo.command(RGIT).args(["apply", "--cached"]), &binary)?;
            assert!(applied.status.success(), "{}", describe(&applied));
            assert_eq!(repo.git(&["show", ":binary"])?.stdout, b"\0new binary\n");

            let restored = input(
                repo.command(RGIT).args([
                    "restore",
                    "-p",
                    "--source=HEAD",
                    "--",
                    "text-crlf",
                    "text-wide",
                ]),
                b"a\na\n",
            )?;
            assert!(restored.status.success(), "{}", describe(&restored));
            assert_eq!(fs::read(repo.root().join("text-crlf"))?, b"old\r\n");
            assert_eq!(fs::read(repo.root().join("text-wide"))?, utf16("old\n"));
            assert_eq!(repo.git(&["show", ":text-crlf"])?.stdout, b"edited\n");
            assert_eq!(repo.git(&["show", ":text-wide"])?.stdout, b"edited\n");
            repo.git(&["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn interactive_rebase_matches_git_across_storage_formats() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let c = Repo::new(hash, refs)?;
            let r = Repo::new(hash, refs)?;
            let mut ids = Vec::new();
            for (repo, tool) in [(&c, "git"), (&r, RGIT)] {
                repo.git(&["branch", "base"])?;
                for name in ["first", "second", "third"] {
                    repo.write(name, name.as_bytes())?;
                    repo.git(&["add", name])?;
                    repo.git(&["commit", "-qm", name])?;
                }
                let sequence = repo.script("sequence", r#"awk 'BEGIN { n=0 } /^pick / { n++; if(n==1) { $1="reword"; print } else if(n==2) { $1="drop"; print } else { print "break"; print } }' "$1" > "$1.new"
mv "$1.new" "$1""#)?;
                let editor = repo.script("editor", r#"printf 'reworded\n' > "$1""#)?;
                checked(
                    repo.command(tool)
                        .args(["rebase", "-i", "base"])
                        .env("GIT_SEQUENCE_EDITOR", &sequence)
                        .env("GIT_EDITOR", &editor),
                )?;
                assert_eq!(
                    repo.git(&["log", "-1", "--format=%s"])?.stdout,
                    b"reworded\n"
                );
                assert!(!repo.root().join("second").exists());
                checked(repo.command(tool).args(["rebase", "--continue"]))?;
                ids.push(repo.git(&["rev-parse", "HEAD"])?.stdout);
                repo.git(&["fsck", "--strict"])?;
            }
            assert_eq!(ids[0], ids[1], "{hash}/{refs}");
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn interactive_edit_todo_recovery_and_merge_preserve_history() -> Result {
    let repo = Repo::new("sha256", "files")?;
    repo.git(&["branch", "base"])?;
    for name in ["first", "second", "third"] {
        repo.write(name, name.as_bytes())?;
        repo.git(&["add", name])?;
        repo.git(&["commit", "-qm", name])?;
    }
    let todo = repo.script(
        "sequence",
        r#"
awk '/^pick / { id[++n]=$2; } END {
  print "label basis"; print "edit", id[1]; print "label side";
  print "reset basis"; print "pick", id[2]; print "merge side";
  print "exec /usr/bin/true"; print "pick", id[3];
}' "$1" > "$1.new"
mv "$1.new" "$1""#,
    )?;
    let start = repo
        .command(RGIT)
        .args(["rebase", "-i", "base"])
        .env("GIT_SEQUENCE_EDITOR", todo)
        .output()?;
    assert!(start.status.success(), "{}", describe(&start));
    repo.rgit(&["commit", "--amend", "-m", "amended"])?;
    let todo = repo.script(
        "edit-todo",
        r#"sed 's/^pick \(.* third\)$/drop \1/' "$1" > "$1.new"; mv "$1.new" "$1""#,
    )?;
    checked(
        repo.command(RGIT)
            .args(["rebase", "--edit-todo"])
            .env("GIT_SEQUENCE_EDITOR", todo),
    )?;
    repo.rgit(&["rebase", "--continue"])?;
    let parents = repo
        .git(&["rev-list", "--parents", "-n", "1", "HEAD"])?
        .stdout;
    assert_eq!(
        parents
            .split(|byte| byte.is_ascii_whitespace())
            .filter(|s| !s.is_empty())
            .count(),
        3
    );
    assert!(repo.root().join("first").is_file());
    assert!(repo.root().join("second").is_file());
    assert!(!repo.root().join("third").exists());
    assert_eq!(
        repo.git(&["log", "-1", "--format=%s", "HEAD^2"])?.stdout,
        b"amended\n"
    );
    repo.git(&["fsck", "--strict"])?;
    Ok(())
}

#[test]
fn interactive_patch_recovers_the_selected_index_image() -> Result {
    let repo = Repo::new("sha1", "files")?;
    repo.write("tracked", AFTER)?;
    let cut = input(
        repo.command(RGIT)
            .args(["add", "-p"])
            .env("RGIT_FAILPOINT", "apply.journal-published:abort"),
        b"s\ny\nn\n",
    )?;
    lifecycle_support::crash::expect_abort(&cut, "apply.journal-published")?;
    assert!(repo.root().join(".git/rgit-apply").is_file());
    let guard = repo.root().join(".git/rgit-apply-operation.lock");
    let before = fs::read(&guard)?;
    let locked = input(repo.command(RGIT).args(["add", "-p"]), b"n\n")?;
    assert_eq!(locked.status.code(), Some(128));
    assert_eq!(fs::read(&guard)?, before);
    fs::remove_file(guard)?;
    fs::remove_file(repo.root().join(".git/index.lock"))?;
    let retry = input(repo.command(RGIT).args(["add", "-p"]), b"n\n")?;
    assert!(retry.status.success(), "{}", describe(&retry));
    assert_eq!(repo.git(&["show", ":tracked"])?.stdout, HALF);
    assert_eq!(fs::read(repo.root().join("tracked"))?, AFTER);
    assert!(!repo.root().join(".git/rgit-apply").exists());
    repo.git(&["fsck", "--strict"])?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn interactive_rebase_exec_is_not_retried_after_interruption() -> Result {
    let repo = Repo::new("sha256", "reftable")?;
    repo.git(&["branch", "base"])?;
    repo.git(&["commit", "--allow-empty", "-qm", "topic"])?;
    let exec = repo.script("exec-command", "printf 'executed\n' >> marker")?;
    let edit = repo.script(
        "sequence",
        &format!("printf '\\nexec {}\\n' >> \"$1\"", exec.display()),
    )?;
    let first = repo
        .command(RGIT)
        .args(["rebase", "-i", "base"])
        .env("GIT_SEQUENCE_EDITOR", edit)
        .env(
            "RGIT_FAILPOINT",
            "integration.interactive-before-exec:abort",
        )
        .output()?;
    lifecycle_support::crash::expect_abort(&first, "integration.interactive-before-exec")?;
    assert!(!repo.root().join("marker").exists());
    fs::remove_file(repo.root().join(".git/worktrees.rgit.lock"))?;
    repo.rgit(&["rebase", "--continue"])?;
    assert!(!repo.root().join("marker").exists());
    assert_eq!(
        repo.git(&["symbolic-ref", "HEAD"])?.stdout,
        b"refs/heads/main\n"
    );
    repo.git(&["fsck", "--strict"])?;
    Ok(())
}

#[test]
fn native_apfs_interactive_patch_and_rebase_gates() -> Result {
    #[cfg(not(target_os = "macos"))]
    eprintln!("SKIP native APFS interactive gates require macOS");
    #[cfg(target_os = "macos")]
    {
        let helper = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/lifecycle_support/apfs_write_gate.py");
        for hash in ["sha1", "sha256"] {
            for refs in ["files", "reftable"] {
                for phase in ["live", "final-unmap"] {
                    let repo = Repo::new(hash, refs)?;
                    let original = b"before\n";
                    repo.write("mapped", original)?;
                    repo.git(&["add", "mapped"])?;
                    repo.git(&["commit", "-qm", "mapped"])?;
                    repo.git(&["commit", "--allow-empty", "-qm", "topic"])?;
                    let output = checked(
                        repo.command("python3")
                            .arg("-I")
                            .arg(&helper)
                            .arg(repo.root())
                            .arg(phase)
                            .args(["::command::", RGIT, "rebase", "-i", "HEAD^"])
                            .args([
                                "::command::",
                                "::stdin-yes::",
                                RGIT,
                                "add",
                                "-p",
                                "--",
                                "mapped",
                            ])
                            .args([
                                "::command::",
                                "::stdin-yes::",
                                RGIT,
                                "restore",
                                "-p",
                                "--source=HEAD",
                                "--",
                                "mapped",
                            ]),
                    )?;
                    let transcript = String::from_utf8(output.stdout)?;
                    if transcript.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                        eprintln!("{transcript}");
                        continue;
                    }
                    assert!(transcript.contains("STATUS PASS APFS"), "{transcript}");
                    let codes = transcript
                        .lines()
                        .filter_map(|line| line.strip_prefix("RESULT "))
                        .filter_map(|line| line.split_once(' ').map(|(code, _)| code))
                        .collect::<Vec<_>>();
                    assert_eq!(codes, ["128", "0", "0"], "{transcript}");
                    let changed = original.iter().map(|byte| byte ^ 1).collect::<Vec<_>>();
                    assert_eq!(repo.git(&["show", ":mapped"])?.stdout, changed);
                    assert_eq!(repo.git(&["show", "HEAD:mapped"])?.stdout, original);
                    assert_eq!(fs::read(repo.root().join("mapped"))?, original);
                    assert!(!repo.root().join(".git/rgit-integration").exists());
                }
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn rebase_exec_refuses_shell_grammar_before_writing_state() -> Result {
    let repo = Repo::new("sha1", "files")?;
    repo.git(&["branch", "base"])?;
    repo.git(&["commit", "--allow-empty", "-qm", "topic"])?;
    let head = repo.git(&["rev-parse", "HEAD"])?.stdout;
    let editor = repo.script(
        "sequence",
        r#"printf '\nexec /usr/bin/true ; /usr/bin/touch marker\n' >> "$1""#,
    )?;
    let rejected = repo
        .command(RGIT)
        .args(["rebase", "-i", "base"])
        .env("GIT_SEQUENCE_EDITOR", editor)
        .output()?;
    assert_eq!(rejected.status.code(), Some(128));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("shell syntax"));
    assert!(!repo.root().join("marker").exists());
    assert!(!repo.root().join(".git/rgit-integration").exists());
    assert_eq!(repo.git(&["rev-parse", "HEAD"])?.stdout, head);
    Ok(())
}

#[test]
fn color_respects_overrides_and_keeps_porcelain_plain() -> Result {
    let repo = Repo::new("sha1", "files")?;
    repo.write("tracked", AFTER)?;
    for (command, prefix) in [
        ("diff", b"\x1b[31m".as_slice()),
        ("status", b"\x1b[31m"),
        ("branch", b"\x1b[32m"),
    ] {
        let key = format!("color.{command}=always");
        let colored = repo.rgit(&["-c", &key, command])?.stdout;
        assert!(
            colored.windows(prefix.len()).any(|bytes| bytes == prefix),
            "{command}"
        );
        let plain = repo.rgit(&["-c", &key, command, "--no-color"])?.stdout;
        assert!(!plain.contains(&0x1b), "{command}");
    }
    let porcelain = repo
        .rgit(&["-c", "color.ui=always", "status", "--porcelain=v2", "-z"])?
        .stdout;
    assert!(!porcelain.contains(&0x1b));
    assert!(porcelain.ends_with(b"\0"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn terminal_pager_and_message_editors_use_literal_programs() -> Result {
    let repo = Repo::new("sha1", "files")?;
    let editor = repo.script(
        "message editor",
        r#"printf '# comment\nMessage from editor\n' > "$1""#,
    )?;
    let mut quoted = std::ffi::OsString::from("'");
    quoted.push(&editor);
    quoted.push("'");
    repo.git(&["config", "core.editor", "/usr/bin/false"])?;
    checked(
        repo.command(RGIT)
            .args(["commit", "--allow-empty"])
            .env("GIT_EDITOR", &quoted),
    )?;
    checked(
        repo.command(RGIT)
            .args(["tag", "-a", "edited"])
            .env("GIT_EDITOR", &quoted),
    )?;
    assert_eq!(
        repo.git(&["log", "-n", "1", "--format=%s"])?.stdout,
        b"Message from editor\n"
    );
    assert_eq!(
        repo.git(&["tag", "-l", "--format=%(contents)", "edited"])?
            .stdout,
        b"Message from editor\n\n"
    );

    if !Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
    {
        eprintln!("SKIP native PTY pager fixture: Python 3 is unavailable");
        return Ok(());
    }
    let pager = repo.script("pager", "printf 'paged\n' >> pager-ran; cat")?;
    repo.git(&[
        "config",
        "pager.log",
        pager.to_str().ok_or("pager path encoding")?,
    ])?;
    let pty = r#"
import os, subprocess, sys
master, slave = os.openpty()
try:
    subprocess.run(sys.argv[1:], stdout=slave, check=True)
finally:
    os.close(slave)
    os.close(master)
"#;
    let run = |flags: &[&str]| {
        checked(
            repo.command("python3")
                .args(["-I", "-c", pty, RGIT])
                .args(flags)
                .args(["log", "-n", "1"])
                .env("TERM", "xterm")
                .env_remove("GIT_PAGER")
                .env_remove("PAGER"),
        )
    };
    run(&[])?;
    assert_eq!(fs::read(repo.root().join("pager-ran"))?, b"paged\n");
    run(&["-P"])?;
    assert_eq!(fs::read(repo.root().join("pager-ran"))?, b"paged\n");
    Ok(())
}
