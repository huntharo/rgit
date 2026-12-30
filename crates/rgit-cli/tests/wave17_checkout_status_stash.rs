//! Compare observable results with Git on independent fixtures.
use crate::support::{Result, git, git_command, in_process, rgit, same};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

fn init(root: &Path) -> Result {
    git(root, &["init", "-qb", "main"])?;
    git(root, &["config", "user.name", "A"])?;
    git(root, &["config", "user.email", "a@b"])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    fs::create_dir(root.join("sub"))?;
    fs::write(root.join("a.txt"), b"old\n")?;
    fs::write(root.join("sub/b.txt"), b"old\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    Ok(())
}

#[test]
fn branch_from_kept_index_and_untracked_stash() -> Result {
    let control = tempfile::tempdir()?;
    let native = tempfile::tempdir()?;
    for root in [control.path(), native.path()] {
        init(root)?;
        same(root, &["stash", "list", "--format=%gd %gs"])?;
        fs::write(root.join("a.txt"), b"staged\n")?;
        git(root, &["add", "a.txt"])?;
        fs::write(root.join("sub/b.txt"), b"worktree\n")?;
        fs::write(root.join("untracked_s.txt"), b"extra\n")?;
        let push = ["stash", "push", "-u", "-k", "-m", "st1"];
        let branch = ["stash", "branch", "from_stash"];
        if root == control.path() {
            git(root, &push)?;
            git(root, &branch)?;
        } else {
            let saved = rgit(root, &push)?;
            assert!(saved.status.success(), "{saved:?}");
            assert_eq!(git(root, &["status", "--porcelain"])?.stdout, b"M  a.txt\n");
            fs::write(root.join("a.txt"), b"local\n")?;
            assert!(!rgit(root, &branch)?.status.success());
            assert_eq!(fs::read(root.join("a.txt"))?, b"local\n");
            fs::write(root.join("a.txt"), b"staged\n")?;
            let applied = rgit(root, &branch)?;
            assert!(applied.status.success(), "{applied:?}");
        }
    }
    for args in [
        &["branch", "--show-current"][..],
        &["status", "--porcelain"],
        &["ls-files", "--stage"],
        &["stash", "list"],
        &["diff"],
    ] {
        assert_eq!(
            git(control.path(), args)?.stdout,
            git(native.path(), args)?.stdout,
            "{args:?}"
        );
    }
    assert_eq!(fs::read(native.path().join("untracked_s.txt"))?, b"extra\n");
    Ok(())
}

#[test]
fn stash_branch_checks_converted_paths_against_the_retained_index() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(
            root,
            &["init", "-qb", "main", &format!("--object-format={hash}")],
        )?;
        git(root, &["config", "user.name", "A"])?;
        git(root, &["config", "user.email", "a@b"])?;
        fs::write(root.join(".gitattributes"), "*.txt text eol=crlf\n")?;
        for path in ["f.txt", "g.txt"] {
            fs::write(root.join(path), b"base\r\n")?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;
        fs::write(root.join("f.txt"), b"staged\r\n")?;
        git(root, &["add", "f.txt"])?;
        fs::write(root.join("g.txt"), b"work\r\n")?;
        fs::write(root.join("u"), b"extra")?;
        assert!(rgit(root, &["stash", "push", "-u", "-k"])?.status.success());
        let branch = ["stash", "branch", "saved"];
        fs::write(root.join("g.txt"), b"local\r\n")?;
        assert!(!rgit(root, &branch)?.status.success());
        assert_eq!(fs::read(root.join("g.txt"))?, b"local\r\n");
        assert_eq!(git(root, &["branch", "--show-current"])?.stdout, b"main\n");
        fs::write(root.join("g.txt"), b"base\r\n")?;
        let result = rgit(root, &branch)?;
        assert!(result.status.success(), "{hash}: {result:?}");
        assert_eq!(git(root, &["show", ":f.txt"])?.stdout, b"staged\n");
        assert_eq!(fs::read(root.join("f.txt"))?, b"staged\r\n");
        assert_eq!(fs::read(root.join("g.txt"))?, b"work\r\n");
        assert_eq!(fs::read(root.join("u"))?, b"extra");
        assert!(git(root, &["stash", "list"])?.stdout.is_empty());
    }
    Ok(())
}

#[test]
fn formatted_stash_list_walks_the_stash_reflog() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root)?;
    for message in ["first", "second"] {
        fs::write(root.join("a.txt"), message)?;
        git(root, &["stash", "push", "-m", message])?;
    }
    for fmt in [
        "--format=%gd%x09%gs",
        "--pretty=format:%gD %H %s",
        "--format=%h %an %at %P",
        "--pretty=oneline",
    ] {
        same(root, &["stash", "list", fmt])?;
    }
    Ok(())
}

#[test]
fn mailinfo_without_date_or_diff() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let input = b"From: A <a@b>\nSubject: [PATCH] test\n\nbody\n";
    let mut child = git_command(root)
        .args(["mailinfo", "git-msg", "git-patch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing stdin")?
        .write_all(input)?;
    let expected = child.wait_with_output()?;
    assert!(expected.status.success());
    for outputs in [["message", "patch"], ["/dev/null", "/dev/null"]] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
        cmd.current_dir(root).arg("mailinfo").args(outputs);
        let actual = in_process(&cmd, input)?;
        assert!(actual.status.success(), "{actual:?}");
        assert_eq!(actual.stdout, expected.stdout);
    }
    assert_eq!(
        fs::read(root.join("git-msg"))?,
        fs::read(root.join("message"))?
    );
    assert_eq!(
        fs::read(root.join("git-patch"))?,
        fs::read(root.join("patch"))?
    );
    Ok(())
}

#[test]
fn dirty_apply_index_is_a_patch_failure_before_publication() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root)?;
    fs::write(root.join("a.txt"), b"new\n")?;
    fs::write(root.join("input"), git(root, &["diff"])?.stdout)?;
    fs::write(root.join("a.txt"), b"dirty\n")?;
    for args in [
        &["apply", "--index", "input"][..],
        &["apply", "--check", "--index", "input"],
    ] {
        let expected = git_command(root).args(args).output()?;
        assert_eq!(expected.status.code(), Some(1));
        let index = fs::read(root.join(".git/index"))?;
        let actual = rgit(root, args)?;
        assert_eq!(actual.status.code(), expected.status.code(), "{actual:?}");
        assert_eq!(actual.stderr, expected.stderr);
        assert_eq!(fs::read(root.join(".git/index"))?, index);
        assert_eq!(fs::read(root.join("a.txt"))?, b"dirty\n");
    }
    Ok(())
}

#[test]
fn status_prunes_only_excluded_parents_and_keeps_tracked_edits() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root)?;
    fs::write(
        root.join(".gitignore"),
        b"sub/\n!sub/b.txt\nbuild/*\n!build/keep/\n",
    )?;
    fs::create_dir_all(root.join("build/keep"))?;
    fs::write(root.join(".git/info/exclude"), b"*.tmp\n")?;
    fs::write(
        root.join("build/keep/.gitignore"),
        b"!visible.tmp\nhidden/\n",
    )?;
    fs::create_dir(root.join("build/keep/hidden"))?;
    fs::write(root.join("build/keep/hidden/child"), b"x")?;
    fs::write(root.join("build/keep/visible.tmp"), b"x")?;
    fs::write(root.join("build/keep/ignored.tmp"), b"x")?;
    fs::write(root.join("build/keep/visible"), b"x")?;
    fs::write(root.join("sub/b.txt"), b"tracked edit\n")?;
    fs::write(root.join("sub/hidden"), b"y")?;
    for args in [
        &["status", "--porcelain"][..],
        &["status", "--porcelain", "-uall"],
        &["status", "--porcelain", "--ignored", "-uall"],
    ] {
        same(root, args)?;
    }
    Ok(())
}

#[test]
fn log_stat_multi_hunk_repeated_lines_match_git() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root)?;
    for version in [0, 1] {
        let mut text = String::new();
        for i in 0..160 {
            if version == 1 && (i % 31 == 1 || i % 31 == 2) {
                text.push_str(&format!(
                    "fn replacement_{i}() {{\n    begin();\n    end();\n}}\n\n"
                ));
            } else {
                text.push_str(&format!(
                    "fn original_{i}() {{\n    begin();\n    check({i});\n    end();\n}}\n\n"
                ));
            }
        }
        fs::write(root.join("many.rs"), text)?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "many"])?;
    }
    same(root, &["log", "-n", "1", "--stat", "--format=%s"])?;
    same(root, &["log", "-n", "1", "--numstat", "--format=%s"])
}

#[cfg(all(unix, debug_assertions))]
#[test]
fn private_checkout_journal_keeps_conversions_and_replays_verbatim_blobs() -> Result {
    use crate::checkout_index_refs_geometric::native;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root)?;
    git(root, &["checkout", "-qb", "side"])?;
    fs::write(
        root.join(".gitattributes"),
        b"* text=auto eol=lf\n*.cmd text eol=crlf\n*.sqlite filter=fixture -text\n",
    )?;
    fs::write(root.join("run.cmd"), b"echo hello\n")?;
    for i in 0..256 {
        fs::write(root.join(format!("file{i}")), format!("row {i}\n"))?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "many"])?;
    git(root, &["checkout", "-q", "main"])?;
    git(root, &["gc", "-q"])?;
    let cut = native(root)
        .args(["checkout", "side"])
        .env("RGIT_FAILPOINT", "checkout.batch-published:error")
        .output()?;
    assert!(!cut.status.success(), "{cut:?}");
    assert!(
        String::from_utf8_lossy(&cut.stderr).contains("checkout.batch-published"),
        "{cut:?}"
    );
    let journal = root.join(".git/checkout-projection.rgit");
    let bytes = fs::read(&journal)?;
    // v3: metadata size, then the number of private physical images.
    let records = bytes
        .strip_prefix(b"rgit checkout v3\n")
        .ok_or("expected a private journal")?;
    assert_eq!(u64::from_be_bytes(records[4..12].try_into()?), 1);
    let retry = native(root).args(["checkout", "side"]).output()?;
    assert!(retry.status.success(), "{retry:?}");
    assert!(!journal.exists());
    assert_eq!(fs::read(root.join("run.cmd"))?, b"echo hello\r\n");
    assert_eq!(fs::read(root.join("file255"))?, b"row 255\n");
    assert!(git(root, &["status", "--porcelain"])?.stdout.is_empty());
    git(root, &["fsck", "--strict"])?;
    Ok(())
}
