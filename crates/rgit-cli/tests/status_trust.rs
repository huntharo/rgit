//! Git shortcuts (stat data, filesystem monitor replies,
//! the untracked cache and `-uno`) compared with independent C Git, plus
//! failpoint evidence that each shortcut skips the work it claims to skip.
//!
//! C Git runs with `GIT_OPTIONAL_LOCKS=0` so it never refreshes the index
//! between steps: both implementations read the same, increasingly stale,
//! recorded state.

#[allow(unused_imports)]
use crate::support;

use std::{
    fs,
    path::Path,
    process::{Command, Output},
    time::{Duration, SystemTime},
};

use support::{Result, git_command};

fn isolate<'a>(command: &'a mut Command, root: &Path) -> &'a mut Command {
    command
        .env("XDG_CONFIG_HOME", root.join(".no-xdg"))
        .env("HOME", root.join(".no-home"))
        .env("GIT_OPTIONAL_LOCKS", "0")
}

/// C Git without optional locks: it reads, but never rewrites, the index.
fn cgit(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut command = git_command(root);
    let output = isolate(&mut command, root).args(args).output()?;
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

/// C Git allowed to refresh the index and its extensions.
fn cgit_refresh(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut command = git_command(root);
    let output = isolate(&mut command, root)
        .env_remove("GIT_OPTIONAL_LOCKS")
        .args(args)
        .output()?;
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn rgit_at(root: &Path, args: &[&str], failpoint: Option<&str>) -> Result<Output> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS");
    isolate(&mut command, root);
    match failpoint {
        Some(failpoint) => command.env("RGIT_FAILPOINT", failpoint),
        None => command.env_remove("RGIT_FAILPOINT"),
    };
    Ok(command.output()?)
}

fn rgit_ok(root: &Path, args: &[&str], failpoint: Option<&str>) -> Result<Vec<u8>> {
    let output = rgit_at(root, args, failpoint)?;
    assert!(
        output.status.success(),
        "rgit {args:?} ({failpoint:?}): {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn write(root: &Path, path: &str, bytes: &[u8]) -> Result {
    let path = root.join(path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, bytes)?;
    Ok(())
}

fn set_mtime(path: &Path, time: SystemTime) -> Result {
    fs::File::options()
        .write(true)
        .open(path)?
        .set_times(fs::FileTimes::new().set_modified(time))?;
    Ok(())
}

/// Replace a file's bytes in place (same inode and size) and restore its
/// modification time, leaving only the change time different.
fn rewrite_keeping_mtime(path: &Path, bytes: &[u8]) -> Result {
    let modified = fs::metadata(path)?.modified()?;
    assert_eq!(fs::metadata(path)?.len(), bytes.len() as u64);
    fs::write(path, bytes)?;
    set_mtime(path, modified)
}

fn repository() -> Result<tempfile::TempDir> {
    let fixture = tempfile::tempdir()?;
    cgit(fixture.path(), &["init", "-q", "-b", "main"])?;
    Ok(fixture)
}

fn commit_all(root: &Path) -> Result {
    cgit_refresh(root, &["add", "-A"])?;
    cgit_refresh(root, &["commit", "-q", "-m", "commit"])?;
    Ok(())
}

const STATUS: &[&str] = &["status", "--porcelain=v1"];

#[test]
fn clean_rows_skip_leaf_opens_even_with_obsolete_setting_disabled() -> Result {
    let fixture = repository()?;
    let root = fixture.path();
    write(root, "file", b"clean\n")?;
    set_mtime(
        &root.join("file"),
        SystemTime::now() - Duration::from_secs(3600),
    )?;
    commit_all(root)?;
    let check = || -> Result {
        for args in [
            STATUS,
            &["diff", "--name-only"],
            &["diff", "HEAD", "--name-only"],
        ] {
            assert_eq!(
                rgit_ok(root, args, Some("inspect.before-leaf-open:error"))?,
                cgit(root, args)?
            );
        }
        Ok(())
    };
    check()?;
    // Reconstruct the retired key only in this regression fixture.
    let obsolete = concat!("rgit.trust", "StatCache");
    cgit(root, &["config", obsolete, "false"])?;
    check()?;
    assert!(rgit_ok(root, &["add", "-u"], Some("add.before-leaf-open:error"))?.is_empty());
    Ok(())
}

#[test]
fn stat_cache_follows_git() -> Result {
    let fixture = repository()?;
    let root = fixture.path();
    write(root, "dir/file", b"aaaa\n")?;
    write(root, "other", b"other\n")?;
    // Older than the index, so neither row is racily clean.
    let past = SystemTime::now() - Duration::from_secs(3600);
    set_mtime(&root.join("dir/file"), past)?;
    set_mtime(&root.join("other"), past)?;
    commit_all(root)?;
    cgit(root, &["config", "core.trustctime", "false"])?;
    // Cross a whole second so the new change time differs even where Git
    // compares seconds only.
    std::thread::sleep(Duration::from_millis(1100));
    rewrite_keeping_mtime(&root.join("dir/file"), b"bbbb\n")?;

    // C Git trusts the matching, non-racy stat data.
    let expected = cgit(root, STATUS)?;
    assert_eq!(expected, b"");
    // Trusted rows are never opened.
    assert_eq!(
        rgit_ok(root, STATUS, Some("inspect.before-leaf-open:error"))?,
        expected
    );

    // A changed ctime is a stat change again when ctime is trusted. Git for
    // Windows records the creation time instead, which an in-place rewrite
    // keeps, so there the row stays trusted.
    cgit(root, &["config", "core.trustctime", "true"])?;
    let expected = cgit(root, STATUS)?;
    let ctime_change: &[u8] = if cfg!(windows) { b"" } else { b" M dir/file\n" };
    assert_eq!(expected, ctime_change);
    assert_eq!(rgit_ok(root, STATUS, None)?, expected);
    // `core.checkStat=minimal` ignores ctime and sub-second times.
    cgit(root, &["config", "core.checkStat", "minimal"])?;
    assert_eq!(rgit_ok(root, STATUS, None)?, cgit(root, STATUS)?);
    Ok(())
}

#[test]
fn racily_clean_entries_are_read() -> Result {
    let fixture = repository()?;
    let root = fixture.path();
    write(root, "file", b"aaaa\n")?;
    // Not older than the index: the recorded stat data cannot prove a
    // same-second edit absent.
    let future = SystemTime::now() + Duration::from_secs(3600);
    set_mtime(&root.join("file"), future)?;
    commit_all(root)?;
    cgit(root, &["config", "core.trustctime", "false"])?;
    rewrite_keeping_mtime(&root.join("file"), b"bbbb\n")?;
    let expected = cgit(root, STATUS)?;
    assert_eq!(expected, b" M file\n");
    assert_eq!(rgit_ok(root, STATUS, None)?, expected);
    Ok(())
}

#[test]
fn untracked_files_no_never_walks() -> Result {
    let fixture = repository()?;
    let root = fixture.path();
    write(root, "a/x", b"x\n")?;
    commit_all(root)?;
    write(root, "u/v/w", b"w\n")?;
    write(root, "a/new/deep", b"deep\n")?;
    let uno = ["status", "--porcelain=v1", "-uno"];
    assert_eq!(
        rgit_ok(root, &uno, Some("inspect.before-untracked-descend:error"))?,
        cgit(root, &uno)?
    );
    assert!(
        !rgit_at(root, STATUS, Some("inspect.before-untracked-descend:error"))?
            .status
            .success(),
        "the walk must reach the failpoint"
    );
    Ok(())
}

// upstream=t7063
#[test]
fn untracked_cache_follows_git_as_it_goes_stale() -> Result {
    let fixture = repository()?;
    let root = fixture.path();
    write(root, "a/x", b"x\n")?;
    write(root, "a/b/y", b"y\n")?;
    write(root, "c/z", b"z\n")?;
    write(root, ".gitignore", b"*.log\n/ign/\n")?;
    commit_all(root)?;
    write(root, "a/u1", b"u\n")?;
    write(root, "d/n1", b"n\n")?;
    write(root, "e.log", b"e\n")?;
    write(root, "ign/i1", b"i\n")?;
    write(root, "c/only/one.log", b"o\n")?;
    cgit(root, &["config", "core.untrackedCache", "true"])?;
    cgit_refresh(root, STATUS)?;
    cgit_refresh(root, STATUS)?;
    let index = fs::read(root.join(".git/index"))?;
    assert!(index.windows(4).any(|window| window == b"UNTR"));

    // Only normal mode reads the cache; `-uall` checks the walk it shares
    // ignore metadata with. (`--ignored` never reads the cache, and rgit
    // lists files rather than collapsing all-ignored directories.)
    let compare = |step: &str| -> Result {
        for args in [STATUS, &["status", "--porcelain=v1", "-uall"][..]] {
            assert_eq!(
                String::from_utf8(rgit_ok(root, args, None)?)?,
                String::from_utf8(cgit(root, args)?)?,
                "{step}: {args:?}"
            );
        }
        Ok(())
    };
    compare("fresh")?;
    // A current cache answers without descending into any directory.
    #[cfg(unix)]
    assert_eq!(
        rgit_ok(root, STATUS, Some("inspect.before-untracked-descend:error"))?,
        cgit(root, STATUS)?
    );

    let steps: [(&str, &dyn Fn() -> Result); 9] = [
        ("new file in a tracked directory", &|| {
            write(root, "a/u2", b"u\n")
        }),
        ("new untracked subdirectory", &|| {
            write(root, "a/b/new/deep", b"d\n")
        }),
        ("untracked directory removed", &|| {
            Ok(fs::remove_dir_all(root.join("d"))?)
        }),
        ("new ignored file", &|| write(root, "f.log", b"f\n")),
        ("directory of ignored files", &|| {
            write(root, "g/only.log", b"g\n")
        }),
        ("untracked file removed", &|| {
            Ok(fs::remove_file(root.join("a/u1"))?)
        }),
        ("info/exclude changed", &|| {
            write(root, ".git/info/exclude", b"/a/u2\n")
        }),
        (".gitignore changed", &|| {
            write(root, ".gitignore", b"*.log\n/ign/\ndeep\n")
        }),
        ("nested .gitignore added", &|| {
            write(root, "c/.gitignore", b"*\n")
        }),
    ];
    for (step, change) in steps {
        change()?;
        compare(step)?;
    }
    // Once C Git refreshes the cache, the shortcut answers again.
    cgit_refresh(root, STATUS)?;
    compare("refreshed")?;
    Ok(())
}

#[cfg(unix)]
fn install_monitor_hook(root: &Path, reply: &str) -> Result {
    let hook = root.join(".git/hooks/monitor");
    support::write_executable(&hook, format!("#!/bin/sh\nprintf '{reply}'\n"))
}

/// A monitored repository whose index marks every row monitor-valid, with
/// `sub/a` then edited behind the monitor's back.
#[cfg(unix)]
fn monitored() -> Result<tempfile::TempDir> {
    let fixture = repository()?;
    let root = fixture.path();
    write(root, "sub/a", b"original\n")?;
    write(root, "b", b"b\n")?;
    commit_all(root)?;
    install_monitor_hook(root, "builtin:fake\\000")?;
    cgit(root, &["config", "core.fsmonitor", "./.git/hooks/monitor"])?;
    cgit(root, &["config", "core.fsmonitorHookVersion", "2"])?;
    cgit_refresh(root, STATUS)?;
    cgit_refresh(root, STATUS)?;
    assert_eq!(cgit(root, &["ls-files", "-f"])?, b"h b\nh sub/a\n");
    write(root, "sub/a", b"modified, longer\n")?;
    Ok(fixture)
}

// upstream=t7527
#[cfg(unix)]
#[test]
fn precise_monitor_replies_are_trusted_like_git() -> Result {
    let fixture = monitored()?;
    let root = fixture.path();
    // The monitor reports nothing, so C Git trusts the valid rows.
    let expected = cgit(root, STATUS)?;
    assert_eq!(expected, b"");
    assert_eq!(rgit_ok(root, STATUS, None)?, expected);

    // A reported path (or its directory) is read again.
    for reply in ["builtin:fake\\000sub/a\\000", "builtin:fake\\000sub/\\000"] {
        install_monitor_hook(root, reply)?;
        let expected = cgit(root, STATUS)?;
        assert_eq!(expected, b" M sub/a\n", "{reply}");
        assert_eq!(rgit_ok(root, STATUS, None)?, expected, "{reply}");
    }
    // A full-scan reply trusts nothing.
    install_monitor_hook(root, "builtin:fake\\000/\\000")?;
    assert_eq!(rgit_ok(root, STATUS, None)?, cgit(root, STATUS)?);
    Ok(())
}

/// The builtin daemon writes its reply and closes at once. macOS refuses
/// socket options on a socket whose peer has shut down; the client must
/// still read the buffered reply instead of discarding the monitor.
#[cfg(unix)]
#[test]
fn daemon_reply_followed_by_close_is_used() -> Result {
    use std::{
        io::{Read, Write},
        os::unix::net::UnixListener,
        thread,
    };
    let fixture = monitored()?;
    let root = fixture.path();
    cgit(root, &["config", "core.fsmonitor", "true"])?;
    let socket = root.join(".git/fsmonitor--daemon.ipc");
    let listener = UnixListener::bind(&socket)?;
    let rounds = 8;
    let server = thread::spawn(move || -> std::io::Result<()> {
        for _ in 0..rounds {
            let (mut stream, _) = listener.accept()?;
            stream.set_read_timeout(Some(Duration::from_secs(10)))?;
            let mut request = [0; 20];
            stream.read_exact(&mut request)?;
            assert_eq!(&request, b"0010builtin:fake0000");
            stream.write_all(b"0011builtin:next\x000000")?;
        }
        Ok(())
    });
    for round in 0..rounds {
        assert_eq!(rgit_ok(root, STATUS, None)?, b"", "round {round}");
    }
    server
        .join()
        .map_err(|_| "mock fsmonitor daemon panicked")??;
    Ok(())
}

/// Without a `TREE` extension, status hashes the index's trees itself and
/// reads HEAD only where they differ; staged changes still match C Git.
#[test]
fn staged_changes_without_a_cache_tree_follow_git() -> Result {
    let fixture = repository()?;
    let root = fixture.path();
    for (path, bytes) in [
        ("a/b/x", &b"x\n"[..]),
        ("a/y", b"y\n"),
        ("c/z", b"z\n"),
        ("d/e/f", b"f\n"),
        ("top", b"top\n"),
    ] {
        write(root, path, bytes)?;
    }
    commit_all(root)?;
    let head = cgit(root, &["ls-tree", "-r", "HEAD"])?;
    let rebuild = |rows: &[u8]| -> Result {
        fs::remove_file(root.join(".git/index"))?;
        let mut command = git_command(root);
        let mut child = isolate(&mut command, root)
            .args(["update-index", "--index-info"])
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        std::io::Write::write_all(child.stdin.as_mut().ok_or("stdin")?, rows)?;
        assert!(child.wait()?.success());
        let index = fs::read(root.join(".git/index"))?;
        assert!(!index.windows(4).any(|window| window == b"TREE"));
        Ok(())
    };
    rebuild(&head)?;
    cgit_refresh(root, &["update-index", "--refresh"])?;
    assert_eq!(rgit_ok(root, STATUS, None)?, cgit(root, STATUS)?);

    // Staged edit, deletion, addition in a new directory and mode change.
    write(root, "a/b/x", b"changed\n")?;
    write(root, "n/new", b"new\n")?;
    cgit_refresh(root, &["add", "a/b/x", "n/new"])?;
    cgit_refresh(root, &["rm", "-q", "--cached", "c/z"])?;
    cgit_refresh(root, &["update-index", "--chmod=+x", "top"])?;
    let mut rows = Vec::new();
    for line in cgit(root, &["ls-files", "-s"])?.split(|&byte| byte == b'\n') {
        if let Some((meta, path)) = line.split_once_tab() {
            let mut fields = meta.split(|&byte| byte == b' ');
            let (Some(mode), Some(id)) = (fields.next(), fields.next()) else {
                continue;
            };
            rows.extend_from_slice(mode);
            rows.extend_from_slice(b" ");
            rows.extend_from_slice(id);
            rows.extend_from_slice(b"\t");
            rows.extend_from_slice(path);
            rows.push(b'\n');
        }
    }
    // A conflict below `d/e` leaves that directory without a computed tree.
    let base = cgit(root, &["rev-parse", "HEAD:d/e/f"])?;
    let base = String::from_utf8(base)?;
    for stage in [1, 2, 3] {
        rows.extend_from_slice(format!("100644 {} {stage}\td/e/g\n", base.trim()).as_bytes());
    }
    // Zeroed stat data: both implementations compare content.
    rebuild(&rows)?;
    assert_eq!(
        String::from_utf8(rgit_ok(root, STATUS, None)?)?,
        String::from_utf8(cgit(root, STATUS)?)?
    );
    // Porcelain v2 carries the object IDs. rgit sorts unmerged rows with the
    // others by path, while C Git lists them last, so compare the row sets.
    let v2 = ["status", "--porcelain=v2", "--branch"];
    let rows = |bytes: Vec<u8>| -> Result<Vec<String>> {
        let mut rows: Vec<String> = String::from_utf8(bytes)?
            .lines()
            .map(str::to_owned)
            .collect();
        rows.sort();
        Ok(rows)
    };
    assert_eq!(rows(rgit_ok(root, &v2, None)?)?, rows(cgit(root, &v2)?)?);
    Ok(())
}

trait SplitTab {
    fn split_once_tab(&self) -> Option<(&[u8], &[u8])>;
}

impl SplitTab for [u8] {
    fn split_once_tab(&self) -> Option<(&[u8], &[u8])> {
        let tab = self.iter().position(|&byte| byte == b'\t')?;
        Some((&self[..tab], &self[tab + 1..]))
    }
}

/// Hide an in-place edit from every stat field except one. Both readers
/// inspect the same checksummed index without refreshing it.
#[cfg(unix)]
#[test]
fn device_change_is_trusted_but_inode_change_rechecks_content() -> Result {
    let fixture = repository()?;
    let root = fixture.path();
    let path = root.join("file");
    write(root, "file", b"aaaa\n")?;
    set_mtime(&path, SystemTime::now() - Duration::from_secs(3600))?;
    commit_all(root)?;
    cgit(root, &["config", "core.trustctime", "false"])?;
    rewrite_keeping_mtime(&path, b"bbbb\n")?;
    let index = root.join(".git/index");
    let original = fs::read(&index)?;
    let end = original.len() - 20;
    for (field, dirty) in [(16, false), (20, true)] {
        let mut bytes = original.clone();
        bytes[12 + field + 3] ^= 1;
        let digest = crate::lifecycle_support::sha::sha1(&bytes[..end]);
        bytes[end..].copy_from_slice(&digest);
        fs::write(&index, &bytes)?;
        for args in [STATUS, &["diff", "--name-only"]] {
            let expected = cgit(root, args)?;
            assert_eq!(!expected.is_empty(), dirty);
            let tripwire = (!dirty).then_some("inspect.before-leaf-open:error");
            assert_eq!(rgit_ok(root, args, tripwire)?, expected);
        }
        assert_eq!(fs::read(&index)?, bytes);
        let tripwire = (!dirty).then_some("add.before-leaf-open:error");
        rgit_ok(root, &["add", "-u"], tripwire)?;
        assert_eq!(
            !cgit(root, &["diff", "--cached", "--name-only"])?.is_empty(),
            dirty
        );
    }
    Ok(())
}

#[test]
fn cached_diff_rebuilds_missing_or_malformed_tree_extensions() -> Result {
    let fixture = repository()?;
    let root = fixture.path();
    write(root, "stable/file", b"stable\n")?;
    write(root, "changed/file", b"old\n")?;
    commit_all(root)?;
    write(root, "changed/file", b"new\n")?;
    cgit_refresh(root, &["add", "changed/file"])?;
    let args = ["diff", "--cached", "--name-status"];
    let expected = cgit(root, &args)?;
    assert_eq!(expected, b"M\tchanged/file\n");
    let index = root.join(".git/index");
    let original = fs::read(&index)?;
    let at = original
        .windows(4)
        .position(|b| b == b"TREE")
        .ok_or("expected cache tree")?;
    let len = u32::from_be_bytes(original[at + 4..at + 8].try_into()?) as usize;
    for malformed in [false, true] {
        let mut bytes = original[..original.len() - 20].to_vec();
        if malformed {
            bytes[at + 8] = b'x'; // The root must have an empty name.
        } else {
            bytes.drain(at..at + 8 + len);
        }
        bytes.extend_from_slice(&crate::lifecycle_support::sha::sha1(&bytes));
        fs::write(&index, &bytes)?;
        assert_eq!(rgit_ok(root, &args, None)?, expected);
        assert_eq!(fs::read(&index)?, bytes);
    }
    Ok(())
}
