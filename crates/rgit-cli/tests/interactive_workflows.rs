//! Black-box comparisons and recovery checks for interactive workflows.

#[allow(unused_imports)]
use crate::lifecycle_support;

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
        let path = self.dir.path().join(name);
        crate::support::write_executable(&path, format!("#!/bin/sh\nset -eu\n{body}\n"))?;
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
fn patch_navigation_skips_decided_hunks_with_crlf_and_no_final_newline() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let git = Repo::new(hash, refs)?;
            let native = Repo::new(hash, refs)?;
            let text = |changed: &[usize]| {
                (0..25)
                    .map(|line| {
                        if changed.contains(&line) {
                            format!("edited {line}")
                        } else {
                            format!("line {line}")
                        }
                    })
                    .collect::<Vec<_>>()
            };
            let after = text(&[0, 12, 24]).join("\r\n");
            for (repo, tool) in [(&git, "git"), (&native, RGIT)] {
                repo.write(".gitattributes", b"tracked text eol=crlf\n")?;
                repo.write("tracked", text(&[]).join("\r\n").as_bytes())?;
                repo.git(&["add", "."])?;
                repo.git(&["commit", "-qm", "CRLF without final newline"])?;
                repo.write("tracked", after.as_bytes())?;
                for (answers, accepted) in [
                    (b"j\ny\nk\ny\nq\n".as_slice(), &[0, 12][..]),
                    (b"j\ny\nk\nd\n", &[12]),
                    (b"j\nn\nk\na\n", &[0, 24]),
                    (b"j\ny\nk\ny\ny\nq\n", &[0, 12, 24]),
                    (b"j\nd\ny\n", &[0]),
                ] {
                    repo.git(&["reset", "HEAD", "--", "tracked"])?;
                    let selection = input(
                        repo.command(tool).args(["add", "-p", "--", "tracked"]),
                        answers,
                    )?;
                    assert!(
                        selection.status.success(),
                        "{tool}: {}",
                        describe(&selection)
                    );
                    let want = text(accepted).join("\n");
                    let actual = repo.git(&["show", ":tracked"])?.stdout;
                    assert_eq!(
                        std::str::from_utf8(&actual)?,
                        want,
                        "{tool} {hash}/{refs}: {answers:?}"
                    );
                    assert_eq!(fs::read(repo.root().join("tracked"))?, after.as_bytes());
                }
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
fn interactive_patch_stages_mode_only_changes_like_git() -> Result {
    use std::os::unix::fs::PermissionsExt;

    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let git = Repo::new(hash, refs)?;
            let native = Repo::new(hash, refs)?;
            let mut stages = Vec::new();
            for (repo, tool) in [(&git, "git"), (&native, RGIT)] {
                repo.git(&["config", "core.fileMode", "true"])?;
                fs::set_permissions(
                    repo.root().join("tracked"),
                    fs::Permissions::from_mode(0o755),
                )?;
                let output = input(
                    repo.command(tool).args(["add", "-p", "--", "tracked"]),
                    b"y\n",
                )?;
                assert!(output.status.success(), "{}", describe(&output));
                let index = repo.git(&["ls-files", "--stage", "tracked"])?.stdout;
                assert!(index.starts_with(b"100755 "));
                stages.push(index);
                assert_eq!(repo.git(&["show", ":tracked"])?.stdout, BEFORE);
            }
            assert_eq!(stages[0], stages[1]);
        }
    }
    Ok(())
}

// upstream=t3424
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
fn interactive_update_refs_matches_git_across_storage_formats() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            for use_config in [false, true] {
                let control = Repo::new(hash, refs)?;
                let native = Repo::new(hash, refs)?;
                let mut refs_after = Vec::new();
                for (repo, tool) in [(&control, "git"), (&native, RGIT)] {
                    repo.git(&["branch", "base"])?;
                    for name in ["first", "second", "tip"] {
                        repo.write(name, name.as_bytes())?;
                        repo.git(&["add", name])?;
                        repo.git(&["commit", "-qm", name])?;
                        if name != "tip" {
                            repo.git(&["branch", &format!("stack-{name}")])?;
                        }
                    }
                    repo.git(&["branch", "held", "stack-first"])?;
                    let linked = repo.dir.path().join("linked");
                    repo.git(&[
                        "worktree",
                        "add",
                        linked.to_str().ok_or("linked path")?,
                        "held",
                    ])?;
                    let before = repo
                        .git(&["rev-parse", "stack-first", "stack-second", "held"])?
                        .stdout;
                    let original = repo.git(&["rev-parse", "held"])?.stdout;
                    let title = repo.script("message", "printf 'rewritten first\\n' > \"$1\"")?;
                    let sequence = repo.script(
                        "sequence",
                        r#"
                        test "$(grep -c '^update-ref refs/heads/stack-' "$1")" = 2
                        if grep -q '^update-ref refs/heads/held' "$1"; then exit 1; fi
                        awk '/^pick / && ++n == 1 { $1="reword" }
                             /^update-ref refs\/heads\/stack-first$/ { print; print "break"; next }
                             { print }' "$1" > "$1.new"
                        mv "$1.new" "$1"
                    "#,
                    )?;
                    let mut args = vec!["rebase", "-i"];
                    if use_config {
                        repo.git(&["config", "rebase.updateRefs", "true"])?;
                    } else {
                        args.push("--update-refs");
                    }
                    args.push("base");
                    checked(
                        repo.command(tool)
                            .args(args)
                            .env("GIT_SEQUENCE_EDITOR", &sequence)
                            .env("GIT_EDITOR", &title),
                    )?;
                    assert_eq!(
                        repo.git(&["rev-parse", "stack-first", "stack-second", "held"])?
                            .stdout,
                        before
                    );
                    checked(repo.command(tool).args(["rebase", "--continue"]))?;
                    assert_eq!(repo.git(&["rev-parse", "held"])?.stdout, original);
                    assert_eq!(
                        repo.git(&["rev-parse", "stack-first", "stack-second"])?
                            .stdout,
                        repo.git(&["rev-parse", "HEAD~2", "HEAD~1"])?.stdout
                    );
                    assert_eq!(
                        repo.git(&["reflog", "show", "-1", "--format=%gs", "stack-first"])?
                            .stdout,
                        b"rewritten during rebase\n"
                    );
                    assert!(!repo.root().join(".git/rebase-merge").exists());
                    repo.git(&["fsck", "--strict"])?;
                    refs_after.push(repo.git(&["show-ref"])?.stdout);
                }
                assert_eq!(refs_after[0], refs_after[1], "{hash}/{refs}");
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn interactive_autosquash_matches_git_with_duplicate_and_chained_targets() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let git = Repo::new(hash, refs)?;
            let native = Repo::new(hash, refs)?;
            let mut snapshots = Vec::new();
            for (repo, tool) in [(&git, "git"), (&native, RGIT)] {
                repo.git(&["branch", "base"])?;
                for (path, message) in [
                    ("first", "duplicate"),
                    ("middle", "unrelated"),
                    ("second", "duplicate"),
                    ("fixup", "fixup! duplicate"),
                    ("chain", "fixup! fixup! duplicate"),
                    ("squash", "squash! unrelated"),
                    (
                        "amend",
                        "amend! duplicate\n\nreplacement subject\n\nreplacement body",
                    ),
                ] {
                    repo.write(path, path.as_bytes())?;
                    repo.git(&["add", path])?;
                    repo.git(&["commit", "-qm", message])?;
                }
                let sequence = repo.script("autosquash", "cp \"$1\" ../todo")?;
                let editor = repo.script("squash-edit", "printf 'edited squash\\n' > \"$1\"")?;
                checked(
                    repo.command(tool)
                        .args(["rebase", "-i", "--autosquash", "base"])
                        .env("GIT_SEQUENCE_EDITOR", sequence)
                        .env("GIT_EDITOR", editor),
                )?;
                let todo = fs::read_to_string(repo.dir.path().join("todo"))?;
                let mut actions = Vec::new();
                for line in todo
                    .lines()
                    .filter(|line| !line.is_empty() && !line.starts_with('#'))
                {
                    let mut fields = line.split_whitespace();
                    let action = fields.next().ok_or("missing rebase action")?;
                    let first = fields.next().ok_or("missing rebase target")?;
                    let (flag, id) = if first.starts_with('-') {
                        (Some(first), fields.next().ok_or("missing rebase target")?)
                    } else {
                        (None, first)
                    };
                    let id = repo.git(&["rev-parse", id])?.stdout;
                    actions.push((action.to_owned(), flag.map(str::to_owned), id));
                }
                let history = repo
                    .git(&["log", "--format=%H %T %B", "base..HEAD"])?
                    .stdout;
                assert!(repo.git(&["status", "--porcelain"])?.stdout.is_empty());
                repo.git(&["fsck", "--strict"])?;
                snapshots.push((actions, history));
            }
            assert_eq!(
                snapshots[0].0, snapshots[1].0,
                "autosquash todo {hash}/{refs}"
            );
            assert_eq!(
                snapshots[0].1, snapshots[1].1,
                "autosquash history {hash}/{refs}"
            );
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

#[cfg(unix)]
#[test]
fn interactive_merge_message_choices_match_git() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let git = Repo::new(hash, refs)?;
            let native = Repo::new(hash, refs)?;
            let mut history = Vec::new();
            for (repo, tool) in [(&git, "git"), (&native, RGIT)] {
                repo.git(&["branch", "base"])?;
                for path in ["first", "second", "third"] {
                    repo.write(path, path.as_bytes())?;
                    repo.git(&["add", path])?;
                    repo.git(&["commit", "-qm", path])?;
                }
                let original = checked(
                    repo.command("git")
                        .env("GIT_AUTHOR_NAME", "Original Merge Author")
                        .args([
                            "commit-tree",
                            "HEAD^{tree}",
                            "-p",
                            "HEAD~2",
                            "-p",
                            "HEAD~1",
                            "-m",
                            "original message",
                        ]),
                )?
                .stdout;
                let original = std::str::from_utf8(&original)?.trim_end();
                let sequence = repo.script(
                    "merges",
                    &format!(
                        r#"
awk -v original='{original}' '/^pick / {{ id[++n]=$2 }} END {{
    print "label basis"; print "pick", id[1]; print "label side";
    print "reset basis"; print "pick", id[2]; print "merge -C", original, "side";
    print "label merged"; print "reset basis"; print "pick", id[3];
    print "merge -c", original, "merged";
}}' "$1" > "$1.new"
mv "$1.new" "$1""#
                    ),
                )?;
                let editor =
                    repo.script("merge-editor", "printf 'edited merge message\\n' > \"$1\"")?;
                checked(
                    repo.command(tool)
                        .args(["rebase", "-i", "base"])
                        .env("GIT_SEQUENCE_EDITOR", sequence)
                        .env("GIT_EDITOR", editor),
                )?;
                for (revision, message) in [
                    ("HEAD", b"edited merge message\n".as_slice()),
                    ("HEAD^2", b"original message\n"),
                ] {
                    assert_eq!(
                        repo.git(&["log", "-1", "--format=%s", revision])?.stdout,
                        message
                    );
                }
                history.push(String::from_utf8(
                    repo.git(&["log", "--format=%H %T %P %an %s", "base..HEAD"])?
                        .stdout,
                )?);
                repo.git(&["fsck", "--strict"])?;
            }
            assert_eq!(history[0], history[1], "{hash}/{refs}");
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn interactive_rebase_recovers_a_durable_cursor_by_continuing_or_aborting() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            for action in ["--continue", "--abort"] {
                let repo = Repo::new(hash, refs)?;
                fs::create_dir(repo.root().join("hidden"))?;
                repo.write("hidden/tracked", b"sparse bytes\n")?;
                repo.git(&["add", "hidden/tracked"])?;
                repo.git(&["commit", "-qm", "hidden baseline"])?;
                repo.git(&["branch", "base"])?;
                repo.write("topic", b"topic bytes\n")?;
                repo.git(&["add", "topic"])?;
                repo.git(&["commit", "-qm", "topic"])?;
                repo.git(&["branch", "stacked"])?;
                repo.git(&["commit", "--allow-empty", "-qm", "tip"])?;
                repo.git(&["sparse-checkout", "set", "--sparse-index", "visible"])?;
                assert!(!repo.root().join("hidden/tracked").exists());
                let before = repo.git(&["rev-parse", "HEAD"])?.stdout;
                let sequence = repo.script(
                    "reword",
                    "sed 's/^pick /reword /' \"$1\" > \"$1.new\"; mv \"$1.new\" \"$1\"",
                )?;
                let editor = repo.script("editor", "printf 'rewritten topic\\n' > \"$1\"")?;
                let stacked = repo.git(&["rev-parse", "stacked"])?.stdout;
                let cut = "integration.interactive-advanced";
                let output = repo
                    .command(RGIT)
                    .args(["rebase", "-i", "--update-refs", "base"])
                    .env("GIT_SEQUENCE_EDITOR", &sequence)
                    .env("GIT_EDITOR", &editor)
                    .env("RGIT_FAILPOINT", format!("{cut}:abort"))
                    .output()?;
                lifecycle_support::crash::expect_abort(&output, cut)?;
                let git_dir = repo.root().join(".git");
                assert!(!git_dir.join("worktrees.rgit.lock").exists());
                assert!(!git_dir.join("rgit-sparse-checkout-operation.lock").exists());
                let locks = [
                    ".guard-worktrees.rgit",
                    ".guard-rgit-sparse-checkout-operation",
                ]
                .map(|name| git_dir.join(name));
                let writers = locks
                    .iter()
                    .map(fs::File::open)
                    .collect::<std::io::Result<Vec<_>>>()?;
                let before_locks = locks
                    .iter()
                    .map(fs::read)
                    .collect::<std::io::Result<Vec<_>>>()?;
                for writer in &writers {
                    writer.try_lock()?;
                }
                assert!(
                    !repo
                        .command(RGIT)
                        .args(["rebase", action])
                        .output()?
                        .status
                        .success()
                );
                for writer in &writers {
                    writer.unlock()?;
                }
                drop(writers);
                for (lock, bytes) in locks.iter().zip(before_locks) {
                    assert_eq!(fs::read(lock)?, bytes);
                }
                checked(
                    repo.command(RGIT)
                        .args(["rebase", action])
                        .env("GIT_EDITOR", editor),
                )?;
                assert_eq!(
                    repo.git(&["symbolic-ref", "HEAD"])?.stdout,
                    b"refs/heads/main\n"
                );
                let after = repo.git(&["rev-parse", "HEAD"])?.stdout;
                assert_eq!(after == before, action == "--abort");
                assert_eq!(
                    repo.git(&["rev-parse", "stacked"])?.stdout == stacked,
                    action == "--abort"
                );
                assert!(repo.git(&["status", "--porcelain"])?.stdout.is_empty());
                assert_eq!(fs::read(repo.root().join("topic"))?, b"topic bytes\n");
                assert!(!repo.root().join("hidden/tracked").exists());
                for entry in fs::read_dir(repo.root().join(".git"))? {
                    let name = entry?.file_name();
                    let name = name.to_string_lossy();
                    assert!(!name.ends_with(".lock") && name != "rebase-merge", "{name}");
                }
                repo.git(&["fsck", "--strict"])?;
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn interactive_exec_and_gpg_program_require_protected_trust_for_git_pointers() -> Result {
    let repo = Repo::new("sha1", "files")?;
    repo.git(&["branch", "base"])?;
    repo.git(&["commit", "--allow-empty", "-qm", "topic"])?;
    let exec = repo.script("exec-command", "printf 'ran\\n' > exec-ran")?;
    let sequence = repo.script(
        "sequence",
        &format!("printf '\\nexec {}\\n' >> \"$1\"", exec.display()),
    )?;
    let gpg = repo.script("mock-gpg", r#"
printf 'ran\n' > gpg-ran
printf '%s\n' '[GNUPG:] SIG_CREATED D 22 8 00 1700000000 89ABCDEF0123456789ABCDEF89ABCDEF01234567' >&2
printf '%s\n' '-----BEGIN PGP SIGNATURE-----' 'test' '-----END PGP SIGNATURE-----'"#)?;
    repo.git(&[
        "config",
        "gpg.program",
        gpg.to_str().ok_or("GnuPG path encoding")?,
    ])?;
    repo.git(&["config", "safe.directory", "*"])?;
    let git_dir = repo.dir.path().join("metadata");
    fs::rename(repo.root().join(".git"), &git_dir)?;
    repo.write(
        ".git",
        format!("gitdir: {}\n", git_dir.display()).as_bytes(),
    )?;
    let rebase = ["rebase", "-i", "base"];
    let commit = ["commit", "-S", "--allow-empty", "-m", "signed"];
    let before = repo.git(&["rev-parse", "HEAD"])?.stdout;
    for (args, marker) in [
        (rebase.as_slice(), "exec-ran"),
        (commit.as_slice(), "gpg-ran"),
    ] {
        let refused = repo
            .command(RGIT)
            .args(args)
            .env("GIT_SEQUENCE_EDITOR", &sequence)
            .output()?;
        assert_eq!(refused.status.code(), Some(128), "{}", describe(&refused));
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("untrusted repository"),
            "{}",
            describe(&refused)
        );
        assert!(!repo.root().join(marker).exists());
        assert!(!git_dir.join("rebase-merge").exists());
        assert_eq!(repo.git(&["rev-parse", "HEAD"])?.stdout, before);
    }
    let safe = format!("safe.directory={}", repo.root().canonicalize()?.display());
    checked(
        repo.command(RGIT)
            .args(["-c", &safe])
            .args(rebase)
            .env("GIT_SEQUENCE_EDITOR", sequence),
    )?;
    checked(repo.command(RGIT).args(["-c", &safe]).args(commit))?;
    assert_eq!(fs::read(repo.root().join("exec-ran"))?, b"ran\n");
    assert_eq!(fs::read(repo.root().join("gpg-ran"))?, b"ran\n");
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
    assert!(!repo.root().join(".git/rgit-apply-operation.lock").exists());
    let guard = repo.root().join(".git/index.lock");
    let before = fs::read(&guard)?;
    let locked = input(repo.command(RGIT).args(["add", "-p"]), b"n\n")?;
    assert_eq!(locked.status.code(), Some(128));
    assert_eq!(fs::read(&guard)?, before);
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
    assert!(!repo.root().join(".git/worktrees.rgit.lock").exists());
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
                    repo.git(&["branch", "stacked"])?;
                    repo.git(&["commit", "--allow-empty", "-qm", "tip"])?;
                    let prior = repo.git(&["rev-parse", "stacked"])?.stdout;
                    let output = checked(
                        repo.command("python3")
                            .arg("-I")
                            .arg(&helper)
                            .arg(repo.root())
                            .arg(phase)
                            .args([
                                "::command::",
                                RGIT,
                                "rebase",
                                "-i",
                                "--update-refs",
                                "HEAD~2",
                            ])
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
                    assert_eq!(repo.git(&["rev-parse", "stacked"])?.stdout, prior);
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
    let run = |flags: &[&str], git_pager: Option<&std::path::Path>| {
        let mut command = repo.command("python3");
        command
            .args(["-I", "-c", pty, RGIT])
            .args(flags)
            .args(["log", "-n", "1"])
            .env("TERM", "xterm")
            .env_remove("GIT_PAGER")
            .env_remove("PAGER");
        if let Some(git_pager) = git_pager {
            command.env("GIT_PAGER", git_pager);
        }
        checked(&mut command)
    };
    run(&[], None)?;
    assert_eq!(fs::read(repo.root().join("pager-ran"))?, b"paged\n");
    run(&["-P"], None)?;
    assert_eq!(fs::read(repo.root().join("pager-ran"))?, b"paged\n");
    let env_pager = repo.script("env-pager", "printf 'environment\\n' >> pager-ran; cat")?;
    run(&[], Some(&env_pager))?;
    assert_eq!(
        fs::read(repo.root().join("pager-ran"))?,
        b"paged\nenvironment\n"
    );
    Ok(())
}
