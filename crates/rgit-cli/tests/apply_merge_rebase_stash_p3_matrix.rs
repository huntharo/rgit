//! PWR-713. Independent patches and histories, with Git inspecting both results.
use crate::{
    checkout_index_refs_geometric::{native, stream},
    support::{Result, git_command},
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use tempfile::{TempDir, tempdir};

struct Pair {
    _home: TempDir,
    roots: [PathBuf; 2],
}

fn command(root: &Path, oracle: bool) -> Command {
    let mut cmd = if oracle {
        git_command(root)
    } else {
        native(root)
    };
    cmd.env("PAGER", "cat")
        .env("GIT_PAGER", "cat")
        .env("GIT_EDITOR", ":")
        .env("GIT_SEQUENCE_EDITOR", ":")
        .env("LC_ALL", "C")
        .env("GIT_AUTHOR_NAME", "Author")
        .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
        .env("GIT_AUTHOR_DATE", "2025-12-01T00:00:00Z")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    cmd
}

fn run(mut cmd: Command, args: &[&str], input: &[u8], code: i32) -> Result<Output> {
    let out = if cmd.get_program() == env!("CARGO_BIN_EXE_rgit")
        && !args.contains(&"--exec")
        && !cmd.get_envs().any(|(k, v)| k == "GIT_DIR" && v.is_some())
    {
        crate::support::in_process(cmd.args(args), input)?
    } else {
        stream(cmd, args, input)?
    };
    assert_eq!(out.status.code(), Some(code), "{args:?} {out:?}");
    Ok(out)
}

impl Pair {
    fn init(hash: &str, refs: &str) -> Result<Self> {
        let home = tempdir()?;
        let roots = ["git", "rgit"].map(|name| home.path().join(name));
        for root in &roots {
            fs::create_dir(root)?;
        }
        let pair = Self { _home: home, roots };
        pair.seed(&[
            "init",
            "-q",
            "-b",
            "main",
            &format!("--object-format={hash}"),
            &format!("--ref-format={refs}"),
        ])?;
        pair.seed(&["config", "core.autocrlf", "false"])?;
        Ok(pair)
    }
    fn new() -> Result<Self> {
        Self::init("sha1", "files")
    }
    fn write(&self, path: &str, data: &[u8]) -> Result {
        for root in &self.roots {
            fs::write(root.join(path), data)?;
        }
        Ok(())
    }
    fn seed(&self, args: &[&str]) -> Result<Vec<u8>> {
        let [a, b] = &self.roots;
        let want = run(command(a, true), args, b"", 0)?.stdout;
        assert_eq!(
            run(command(b, true), args, b"", 0)?.stdout,
            want,
            "{args:?}"
        );
        Ok(want)
    }
    fn commit(&self, message: &str) -> Result {
        self.seed(&["add", "-A"])?;
        self.seed(&["commit", "-qm", message])?;
        Ok(())
    }
    fn both(&self, args: &[&str], input: &[u8], code: i32) -> Result<[Output; 2]> {
        let [a, b] = &self.roots;
        Ok([
            run(command(a, true), args, input, code)?,
            run(command(b, false), args, input, code)?,
        ])
    }
    fn state(&self) -> Result {
        self.seed(&["cat-file", "commit", "HEAD"])?;
        self.seed(&["ls-files", "--stage", "-z"])?;
        self.seed(&["diff", "--binary"])?;
        self.seed(&["status", "--porcelain", "-z"])?;
        Ok(())
    }
    fn diverge(&self) -> Result {
        self.write("base", b"original\n")?;
        self.commit("base")?;
        self.seed(&["switch", "-qc", "topic"])?;
        self.write("feature", b"topic content\n")?;
        self.commit("feature title\n\nfirst line\nsecond line\n\nfinal paragraph")?;
        self.seed(&["switch", "-q", "main"])?;
        self.write("advance", b"upstream\n")?;
        self.commit("advance")
    }
}

// upstream=t4102
// upstream=t4106
// upstream=t4112
#[test]
fn rename_reports_stdin_and_reverse_index() -> Result {
    let p = Pair::new()?;
    p.write("old name", b"one\ntwo\nthree\nfour\n")?;
    p.commit("base")?;
    p.seed(&["mv", "old name", "new name"])?;
    p.write("new name", b"one\ntwo\nthree\nfive\n")?;
    p.seed(&["add", "-A"])?;
    let diff = p.seed(&["diff", "--cached", "-M"])?;
    assert!(diff.windows(11).any(|w| w == b"rename from"));
    p.seed(&["reset", "--hard", "-q", "HEAD"])?;
    for args in [
        &["apply", "--numstat"][..],
        &["apply", "--check", "--index", "-"],
        &["apply", "--apply", "--index", "--stat", "--summary", "-"],
        &["apply", "--apply", "-R", "--index", "--stat", "--summary"],
    ] {
        let [want, got] = p.both(args, &diff, 0)?;
        assert_eq!(want.stdout, got.stdout, "{args:?}");
        p.state()?;
    }
    assert!(p.seed(&["diff", "--cached"])?.is_empty());
    Ok(())
}

// upstream=t4109
// upstream=t4110
// upstream=t4118
// upstream=t4121
#[test]
fn scan_multifragment_and_blank_context() -> Result {
    let p = Pair::new()?;
    p.write("page", b"first\n\nsecond\nthird\nfourth\nlast\n")?;
    p.commit("base")?;
    let diff=b"Cover note\n--- summary follows\n\n--- a/page\t2024-01-02\n+++ b/page\t2024-01-03\n@@ -1,2 +1,3 @@\n-first\n+start\n+extra\n\n@@ -5,2 +6,2 @@\n fourth\n-last\n+finish\n";
    let [a, b] = p.both(&["apply", "--index", "--numstat"], diff, 0)?;
    assert_eq!(a.stdout, b.stdout);
    assert_eq!(a.stdout, b"3\t2\tpage\n");
    p.both(&["apply", "--index"], diff, 0)?;
    p.state()?;
    let zero = b"--- a/page\n+++ b/page\n@@ -4 +4 @@\n-second\n+revised\n";
    p.both(&["apply", "--check"], zero, 1)?;
    p.both(&["apply", "--unidiff-zero"], zero, 0)?;
    p.state()
}

// upstream=t4125
#[test]
fn whitespace_fuzz_preserves_context_and_fixes_additions() -> Result {
    let p = Pair::new()?;
    p.write("page", b"local\tspacing\nbefore\nend\n")?;
    p.commit("base")?;
    let diff =
        b"--- a/page\n+++ b/page\n@@ -1,3 +1,3 @@\n local  spacing\n-before\n+after   \n end\n";
    p.both(&["apply", "--whitespace=fix", "--check"], diff, 1)?;
    p.both(
        &[
            "apply",
            "--ignore-space-change",
            "--whitespace=fix",
            "--index",
        ],
        diff,
        0,
    )?;
    assert_eq!(p.seed(&["show", ":page"])?, b"local\tspacing\nafter\nend\n");
    p.state()?;
    p.write("page", b"local\tspacing   \nafter\nend\n")?;
    let repair =
        b"--- a/page\n+++ b/page\n@@ -1,3 +1,3 @@\n local\tspacing\n-after\n+fixed\n end\n";
    p.both(&["apply", "--whitespace=fix"], repair, 0)?;
    for root in &p.roots {
        assert_eq!(
            fs::read(root.join("page"))?,
            b"local\tspacing\nfixed\nend\n"
        );
    }
    p.state()
}

// upstream=t4131
#[test]
fn fake_ancestor_uses_preimage_and_mode_only_index() -> Result {
    for (hash, refs) in [("sha1", "files"), ("sha256", "reftable")] {
        let p = Pair::init(hash, refs)?;
        p.write("page", b"before\n")?;
        p.write("script", b"echo test\n")?;
        p.commit("base")?;
        let original = p.seed(&["ls-files", "--stage"])?;
        p.write("page", b"after\n")?;
        p.write("created", b"new\n")?;
        p.seed(&["add", "-A"])?;
        p.seed(&["update-index", "--chmod=+x", "script"])?;
        let patch = p.seed(&["diff", "--cached"])?;
        p.seed(&["reset", "--hard", "-q", "HEAD"])?;
        p.write("page", b"different\n")?;
        p.commit("advance")?;
        let args = ["apply", "--build-fake-ancestor=ancestor"];
        p.both(&args, &patch, 0)?;
        for root in &p.roots {
            let mut cmd = command(root, true);
            cmd.env("GIT_INDEX_FILE", root.join("ancestor"));
            assert_eq!(run(cmd, &["ls-files", "--stage"], b"", 0)?.stdout, original);
            assert_eq!(fs::read(root.join("page"))?, b"different\n");
        }
        let path = p.roots[1].join("ancestor");
        let before = fs::read(&path)?;
        p.both(&args, b"--- a/page\n+++ b/page\n@@ -1 +1 @@\n-x\n+y\n", 128)?;
        p.write("ancestor.lock", b"held")?;
        p.both(&args, &patch, 128)?;
        assert_eq!(fs::read(path)?, before);
        assert_eq!(fs::read(p.roots[1].join("ancestor.lock"))?, b"held");
        p.state()?;
    }
    Ok(())
}

// upstream=t4256
#[test]
fn flowed_mail_decodes_message_and_patch() -> Result {
    for (params, body) in [("", "join words"), ("; delsp=yes", "joinwords")] {
        let p = Pair::new()?;
        p.write("page", b"top\nbefore\n")?;
        p.commit("base")?;
        let mail = format!(
            "From: Writer <writer@example.invalid>\nSubject: [PATCH] update\nDate: Sat, 18 Nov 2023 13:15:00 +0000\nContent-Type: text/plain; format=flowed{params}\n\njoin \nwords\n---\ndiff --git a/page b/page\n--- a/page\n+++ b/page\n@@ -1,2 +1,2 @@\n  top\n-before\n+after\n"
        );
        let [want, got] = p.both(&["am"], mail.as_bytes(), 0)?;
        assert_eq!(got.stdout, want.stdout);
        assert_eq!(got.stderr, want.stderr);
        assert_eq!(
            p.seed(&["log", "-1", "--format=%b"])?,
            format!("{body}\n\n").as_bytes()
        );
        p.state()?;
    }
    Ok(())
}

// upstream=t6419
#[test]
fn case_only_rename_carries_local_edits() -> Result {
    let p = Pair::new()?;
    p.seed(&["config", "core.ignorecase", "true"])?;
    p.write("notes", b"one\ntwo\nthree\n")?;
    p.commit("base")?;
    p.seed(&["switch", "-qc", "topic"])?;
    p.seed(&["mv", "notes", "temp"])?;
    p.seed(&["mv", "temp", "Notes"])?;
    p.seed(&["commit", "-qm", "capitalize"])?;
    p.seed(&["switch", "-q", "main"])?;
    p.write("notes", b"one\nchanged\nthree\n")?;
    p.commit("update")?;
    p.both(&["merge", "-m", "integrate", "topic"], b"", 0)?;
    assert_eq!(p.seed(&["ls-files"])?, b"Notes\n");
    for root in &p.roots {
        assert_eq!(fs::read(root.join("Notes"))?, b"one\nchanged\nthree\n");
    }
    p.state()
}

// upstream=t6421
#[test]
fn partial_merge_fetches_missing_topic_blob() -> Result {
    let mut p = Pair::new()?;
    p.diverge()?;
    p.seed(&["config", "uploadpack.allowFilter", "true"])?;
    p.seed(&["config", "uploadpack.allowAnySHA1InWant", "true"])?;
    for root in &mut p.roots {
        let client = root.with_extension("partial");
        let mut cmd = command(root, true);
        cmd.args([
            "clone",
            "-q",
            "--no-local",
            "--filter=blob:none",
            "--sparse",
        ])
        .arg(&*root)
        .arg(&client);
        run(cmd, &[], b"", 0)?;
        *root = client;
        let mut offline = command(root, true);
        offline.env("GIT_NO_LAZY_FETCH", "1");
        let missing = run(
            offline,
            &["rev-list", "--all", "--objects", "--missing=print"],
            b"",
            0,
        )?;
        assert!(
            missing
                .stdout
                .split(|&b| b == b'\n')
                .any(|line| line.starts_with(b"?"))
        );
    }
    p.both(
        &[
            "merge",
            "--no-progress",
            "--no-stat",
            "-m",
            "integrate",
            "origin/topic",
        ],
        b"",
        0,
    )?;
    for root in &p.roots {
        assert_eq!(fs::read(root.join("feature"))?, b"topic content\n");
    }
    p.state()
}

// upstream=t7614
#[test]
fn merge_signoff_last_flag_and_deferred_message() -> Result {
    let p = Pair::new()?;
    p.diverge()?;
    for options in [
        &["--signoff"][..],
        &["--signoff", "--no-signoff"],
        &["--no-signoff", "--signoff", "-m", "chosen"],
        &["--no-commit", "--signoff"],
    ] {
        let mut args = vec!["merge", "--no-edit"];
        args.extend_from_slice(options);
        args.push("topic");
        p.both(&args, b"", 0)?;
        if options.contains(&"--no-commit") {
            let [a, b] = &p.roots;
            assert_eq!(
                fs::read(a.join(".git/MERGE_MSG"))?,
                fs::read(b.join(".git/MERGE_MSG"))?
            );
            p.both(&["merge", "--abort"], b"", 0)?;
        } else {
            p.state()?;
            p.seed(&["reset", "-q", "--hard", "HEAD^"])?;
        }
    }
    Ok(())
}

// upstream=t7606
// upstream=t7609
// upstream=t3409
#[test]
fn external_merge_and_shell_exec_refuse_before_writes() -> Result {
    let p = Pair::new()?;
    p.diverge()?;
    p.seed(&["config", "mergetool.probe.cmd", "echo invoked > marker"])?;
    let [a, b] = &p.roots;
    let before = fs::read(b.join(".git/index"))?;
    for (args, git_code, reason) in [
        (
            &["merge", "-s", "unknown-pwr713", "topic"][..],
            1,
            "merge strategy",
        ),
        (&["mergetool", "--tool-help"], 0, "external merge tools"),
        (
            &["rebase", "--exec", "echo invoked > marker", "topic"],
            0,
            "shell syntax",
        ),
    ] {
        for (root, oracle) in [(a, true), (b, false)] {
            let mut cmd = command(root, oracle);
            if args[0] == "rebase" {
                cmd.env("GIT_DIR", root.join(".git"))
                    .env("GIT_WORK_TREE", root);
            }
            let out = run(cmd, args, b"", if oracle { git_code } else { 128 })?;
            if !oracle {
                assert!(
                    String::from_utf8_lossy(&out.stderr).contains(reason),
                    "{out:?}"
                );
                assert!(!root.join("marker").exists());
                assert!(!root.join(".git/rgit-integration").exists());
                assert_eq!(before, fs::read(root.join(".git/index"))?);
            }
        }
    }
    assert!(a.join("marker").is_file());
    assert_eq!(
        run(command(b, true), &["log", "-1", "--format=%s"], b"", 0)?.stdout,
        b"advance\n"
    );
    Ok(())
}

// upstream=t3408
// upstream=t3433
#[test]
fn multiline_rebase_preserves_upstream_mode() -> Result {
    let p = Pair::new()?;
    p.seed(&["config", "core.filemode", "false"])?;
    p.write("task", b"start\n")?;
    p.commit("base")?;
    p.seed(&["switch", "-qc", "topic"])?;
    p.write("task", b"start\nfinish\n")?;
    p.commit("edit task\n\nline one\nline two\n\nlast paragraph")?;
    p.seed(&["switch", "-q", "main"])?;
    p.seed(&["update-index", "--chmod=+x", "task"])?;
    p.seed(&["commit", "-qm", "make executable"])?;
    p.seed(&["switch", "-q", "topic"])?;
    p.both(&["rebase", "-m", "main"], b"", 0)?;
    assert!(p.seed(&["ls-files", "--stage"])?.starts_with(b"100755 "));
    assert_eq!(p.seed(&["show", "HEAD:task"])?, b"start\nfinish\n");
    p.state()
}

// upstream=t3908
#[test]
fn linked_stash_shares_stack_but_isolates_checkout() -> Result {
    let mut p = Pair::new()?;
    p.write("page", b"base\n")?;
    p.commit("base")?;
    let main = p.roots.clone();
    for root in &mut p.roots {
        let linked = root.with_extension("linked");
        let mut add = command(root, true);
        add.args(["worktree", "add", "-q", "-b", "linked"])
            .arg(&linked);
        run(add, &[], b"", 0)?;
        *root = linked;
    }
    p.write("page", b"staged\n")?;
    p.seed(&["add", "page"])?;
    p.write("page", b"unstaged\n")?;
    p.both(&["stash", "push", "-m", "from linked"], b"", 0)?;
    p.state()?;
    for (root, linked) in main.iter().zip(&p.roots) {
        let shared = run(command(root, true), &["rev-parse", "refs/stash"], b"", 0)?;
        assert_eq!(
            shared.stdout,
            run(command(linked, true), &["rev-parse", "refs/stash"], b"", 0)?.stdout
        );
        assert_eq!(fs::read(linked.join("page"))?, b"base\n");
    }
    p.both(&["stash", "apply", "--index"], b"", 0)?;
    assert_eq!(p.seed(&["show", ":page"])?, b"staged\n");
    p.state()?;
    for root in main {
        assert_eq!(fs::read(root.join("page"))?, b"base\n");
        assert!(
            run(command(&root, true), &["status", "--porcelain"], b"", 0)?
                .stdout
                .is_empty()
        );
    }
    Ok(())
}
