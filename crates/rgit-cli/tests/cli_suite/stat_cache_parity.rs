//! C Git's raw stat comparison must accept the index rgit publishes, without
//! any refresh in between (PWR-918). `git diff-files` neither refreshes the
//! index nor trusts a cleared stat field, so it reports every row whose
//! recorded stat data does not describe the installed file.
#![cfg(unix)]
use crate::support::{Result, git, git_command, rgit};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    time::{Duration, SystemTime},
};

fn text(root: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(git(root, args)?.stdout)?)
}

fn raw_differences(root: &Path) -> Result<String> {
    text(root, &["diff-files", "--name-status"])
}

fn assert_raw_clean(root: &Path, context: &str) -> Result {
    // `--quiet` compares the content behind a stale row and still succeeds.
    // The raw list shows the row itself.
    let status = git_command(root).args(["diff-files", "--quiet"]).status()?;
    let stale = raw_differences(root)?;
    assert!(
        status.success() && stale.is_empty(),
        "{context}: stale rows\n{stale}{}",
        text(root, &["ls-files", "--debug"])?
    );
    Ok(())
}

fn rgit_ok(root: &Path, args: &[&str]) -> Result {
    let output = rgit(root, args)?;
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn relink(target: &str, link: &Path) -> Result {
    if link.symlink_metadata().is_ok() {
        fs::remove_file(link)?;
    }
    Ok(symlink(target, link)?)
}

/// Two commits that change every kind of leaf, and leave others alone.
fn fixture(root: &Path) -> Result {
    git(root, &["init", "-qb", "main"])?;
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.com"])?;
    fs::create_dir_all(root.join("dir/deep"))?;
    fs::write(
        root.join(".gitattributes"),
        "*.crlf text eol=crlf\n*.id ident\n",
    )?;
    for i in 0..6 {
        fs::write(root.join(format!("dir/deep/f{i}")), format!("base {i}\n"))?;
    }
    fs::write(root.join("run.sh"), "#!/bin/sh\n")?;
    fs::write(root.join("becomes-exec"), "same\n")?;
    fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o755))?;
    fs::write(root.join("t.crlf"), "x\r\ny\r\n")?;
    fs::write(root.join("kept.crlf"), "kept\r\n")?;
    fs::write(root.join("v.id"), "$Id$\nbase\n")?;
    fs::write(root.join("empty"), "")?;
    fs::write(root.join("removed"), "gone\n")?;
    relink("run.sh", &root.join("link"))?;
    relink("empty", &root.join("dir/kept-link"))?;
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", "base"])?;
    git(root, &["checkout", "-qb", "side"])?;
    for i in 0..3 {
        fs::write(root.join(format!("dir/deep/f{i}")), format!("side {i}\n"))?;
    }
    fs::write(root.join("run.sh"), "#!/bin/sh\ntrue\n")?;
    fs::set_permissions(root.join("becomes-exec"), fs::Permissions::from_mode(0o755))?;
    fs::write(root.join("t.crlf"), "x\r\nz\r\nw\r\n")?;
    fs::write(root.join("v.id"), "$Id$\nside\n")?;
    fs::write(root.join("dir/new"), "new\n")?;
    fs::write(root.join("dir/new-empty"), "")?;
    fs::remove_file(root.join("removed"))?;
    relink("dir/deep/f0", &root.join("link"))?;
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", "side"])?;
    git(root, &["checkout", "-q", "main"])?;
    Ok(())
}

/// Give all worktree files and the index chosen ages, then let C Git record
/// the stat data. Returns whether the result is raw-clean to begin with.
fn settle(root: &Path, files: SystemTime, index: SystemTime) -> Result {
    for path in text(root, &["ls-files"])?.lines() {
        let path = root.join(path);
        if path.symlink_metadata()?.is_file() {
            fs::File::options()
                .write(true)
                .open(&path)?
                .set_modified(files)?;
        }
    }
    git(root, &["update-index", "-q", "--refresh"])?;
    fs::File::options()
        .write(true)
        .open(root.join(".git/index"))?
        .set_modified(index)?;
    assert_raw_clean(root, "fixture")
}

#[test]
fn checkout_and_fast_forward_leave_no_stale_rows() -> Result {
    let commands: &[&[&str]] = &[
        &["checkout", "side"],
        &["checkout", "--detach", "side"],
        &["switch", "side"],
        &["merge", "--ff-only", "side"],
        &["checkout", "side", "--", "."],
    ];
    // Whole seconds, a shared second and an ordinary older checkout. The
    // shared second is what a fresh checkout or clone leaves behind.
    let second = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let ages = [
        ("settled", second, second + Duration::from_secs(60)),
        (
            "same second",
            second + Duration::from_millis(100),
            second + Duration::from_millis(900),
        ),
        ("same instant", second, second),
    ];
    for version in ["2", "4"] {
        for (age, files, index) in ages {
            for args in commands {
                let tmp = tempfile::tempdir()?;
                let root = tmp.path();
                fixture(root)?;
                git(root, &["update-index", "--index-version", version])?;
                settle(root, files, index)?;
                rgit_ok(root, args)?;
                let context = format!("{args:?}, index v{version}, {age}");
                assert_raw_clean(root, &context)?;
                git(root, &["update-index", "-q", "--refresh"])?;
                assert_eq!(raw_differences(root)?, "", "{context}: after refresh");
                git(root, &["fsck", "--strict", "--no-dangling"])?;
            }
        }
    }
    Ok(())
}

#[test]
fn index_extensions_survive_the_stat_update() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fixture(root)?;
    git(root, &["config", "core.untrackedCache", "true"])?;
    git(root, &["update-index", "--untracked-cache"])?;
    git(root, &["status", "--porcelain"])?;
    rgit_ok(root, &["checkout", "side"])?;
    assert_raw_clean(root, "untracked cache")?;
    assert_eq!(git(root, &["status", "--porcelain"])?.stdout, b"");
    git(root, &["fsck", "--strict", "--no-dangling"])?;
    Ok(())
}

/// The recorded stat must describe only content rgit installed or proved.
#[test]
fn local_edits_never_look_clean() -> Result {
    let second = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for args in [
        &["checkout", "side"][..],
        &["merge", "--ff-only", "side"],
        &["add", "dir/deep/f5"],
    ] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fixture(root)?;
        settle(
            root,
            second + Duration::from_millis(100),
            second + Duration::from_millis(500),
        )?;
        // Same size, same second, later than the index: a reader that
        // compares whole seconds cannot tell this edit from the old file.
        let edited = root.join("dir/deep/f4");
        fs::write(&edited, "edit 4\n")?;
        fs::File::options()
            .write(true)
            .open(&edited)?
            .set_modified(second + Duration::from_millis(700))?;
        rgit_ok(root, args)?;
        assert_eq!(
            text(root, &["diff-files", "--name-only"])?,
            "dir/deep/f4\n",
            "{args:?}"
        );
        assert_eq!(
            text(root, &["status", "--porcelain", "-uno", "dir/deep/f4"])?,
            " M dir/deep/f4\n",
            "{args:?}"
        );
    }
    Ok(())
}

#[test]
fn a_carried_merge_stays_modified() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    let lines = |first: &str, last: &str| format!("{first}\nb\nc\nd\ne\nf\n{last}\n");
    fs::write(root.join("f"), lines("a", "z"))?;
    git(root, &["add", "f"])?;
    git(root, &["commit", "-qm", "base"])?;
    git(root, &["checkout", "-qb", "side"])?;
    fs::write(root.join("f"), lines("A", "z"))?;
    git(root, &["commit", "-qam", "side"])?;
    git(root, &["checkout", "-q", "main"])?;
    fs::write(root.join("f"), lines("a", "Z"))?;
    rgit_ok(root, &["checkout", "--merge", "side"])?;
    assert_eq!(fs::read_to_string(root.join("f"))?, lines("A", "Z"));
    assert_eq!(text(root, &["diff-files", "--name-only"])?, "f\n");
    assert_eq!(text(root, &["status", "--porcelain"])?, " M f\n");
    Ok(())
}

/// Like C Git, checkout and merge refresh rows they carry over: a file that
/// was only touched, or replaced by an identical copy, gets its new stat
/// data. A file that was really edited keeps its mismatch.
#[test]
fn carried_rows_are_refreshed() -> Result {
    for args in [
        &["checkout", "main"][..],
        &["switch", "main"],
        &["merge", "--ff-only", "main"],
        &["merge", "--no-ff", "-m", "merged", "main"],
    ] {
        let mut raw = Vec::new();
        for rgit in [false, true] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            git(root, &["init", "-qb", "main"])?;
            git(root, &["config", "user.name", "Test"])?;
            git(root, &["config", "user.email", "test@example.com"])?;
            fs::write(root.join(".gitattributes"), "crlf text eol=crlf\n")?;
            for name in ["touched", "copied", "edited", "resized", "changes"] {
                fs::write(root.join(name), format!("{name}\n"))?;
            }
            fs::write(root.join("crlf"), "one\r\ntwo\r\n")?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", "base"])?;
            git(root, &["branch", "base"])?;
            fs::write(root.join("changes"), "changed\n")?;
            git(root, &["commit", "-qam", "next"])?;
            git(root, &["checkout", "-q", "base"])?;
            let old = SystemTime::now() - Duration::from_secs(86_400);
            for name in ["touched", "crlf"] {
                let file = fs::File::options().write(true).open(root.join(name))?;
                file.set_modified(old)?;
            }
            fs::copy(root.join("copied"), root.join("new"))?;
            fs::rename(root.join("new"), root.join("copied"))?;
            fs::write(root.join("edited"), "EDITED\n")?;
            fs::write(root.join("resized"), "a longer line\n")?;
            for name in ["copied", "edited", "resized"] {
                let file = fs::File::options().write(true).open(root.join(name))?;
                file.set_modified(old)?;
            }
            if rgit {
                rgit_ok(root, args)?;
            } else {
                git(root, args)?;
            }
            raw.push(text(root, &["diff-files", "--name-only"])?);
            assert_eq!(
                text(root, &["status", "--porcelain", "-uno"])?,
                " M edited\n M resized\n",
                "{args:?}"
            );
        }
        assert_eq!(raw[0], "edited\nresized\n", "C Git {args:?}");
        assert_eq!(raw[1], raw[0], "{args:?}");
    }
    Ok(())
}

/// ADR-0010: a write through a live shared mapping on APFS changes no stat
/// field. A racy row that matches its file exactly is still not proven.
#[cfg(target_os = "macos")]
#[test]
fn a_live_mapping_never_makes_a_racy_row_look_clean() -> Result {
    const SCRIPT: &str = r#"
import mmap, os, subprocess, sys
rgit, root = sys.argv[1:]
os.chdir(root)
second = 1_600_000_000
def git(*args):
    return subprocess.run(["git", "--no-optional-locks", *args], check=True, capture_output=True).stdout
with open("mapped", "r+b") as file, mmap.mmap(file.fileno(), 0) as view:
    # Dirty the page first: only later stores leave every timestamp alone.
    view[:3] = b"old"
    view.flush()
    os.utime("mapped", ns=(second * 10**9 + 10**8,) * 2)
    subprocess.run(["git", "update-index", "--refresh"], check=True)
    os.utime(".git/index", ns=(second * 10**9 + 5 * 10**8,) * 2)
    before = os.stat("mapped")
    view[:3] = b"new"
    after = os.stat("mapped")
    if (before.st_mtime_ns, before.st_ctime_ns) != (after.st_mtime_ns, after.st_ctime_ns):
        print("SKIP: the store updated the timestamps")
        sys.exit()
    open("other", "w").write("other\n")
    subprocess.run([rgit, "add", "other"], check=True)
    assert git("diff-files", "--name-only") == b"mapped\n", git("ls-files", "--debug")
"#;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    fs::write(root.join("mapped"), "old content\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    let mut command = std::process::Command::new("python3");
    for (key, value) in git_command(root).get_envs() {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    let output = command
        .args(["-c", SCRIPT, env!("CARGO_BIN_EXE_rgit")])
        .arg(root)
        .output()?;
    eprint!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(output.status.success(), "{output:?}");
    Ok(())
}
