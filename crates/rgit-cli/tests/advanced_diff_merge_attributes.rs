//! Black-box interoperability and publication checks for PWR-443.
#![forbid(unsafe_code)]

#[allow(dead_code)]
mod support;
#[allow(dead_code)]
mod wave6_support;

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
use support::{Result, git, git_command};
use wave6_support::{
    Driver::{Git, Rgit},
    init, pipe,
};

fn command(driver: wave6_support::Driver, root: &Path) -> Command {
    let mut command = wave6_support::command(driver, root);
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env("GIT_CONFIG_COUNT", "0");
    command
}

fn run(driver: wave6_support::Driver, root: &Path, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut command = command(driver, root);
    command.args(args);
    if input.is_empty() {
        Ok(command.output()?)
    } else {
        pipe(&mut command, input)
    }
}

fn success(
    driver: wave6_support::Driver,
    root: &Path,
    args: &[&str],
    input: &[u8],
) -> Result<Vec<u8>> {
    let output = run(driver, root, args, input)?;
    assert!(
        output.status.success(),
        "{driver:?} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn matrix(mut test: impl FnMut(&Path, &Path) -> Result) -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let left = tempfile::tempdir()?;
            let right = tempfile::tempdir()?;
            if init(left.path(), hash, refs)? && init(right.path(), hash, refs)? {
                test(left.path(), right.path())?;
            }
        }
    }
    Ok(())
}

fn commit(root: &Path, message: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", message])?;
    Ok(())
}

fn before_binary() -> Vec<u8> {
    let mut seed = 0x443u64;
    (0..8192)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        })
        .collect()
}

#[test]
fn binary_patches_apply_in_both_directions_across_formats() -> Result {
    matrix(|left, right| {
        let before = before_binary();
        let mut after = before.clone();
        after[100..110].fill(0);
        for root in [left, right] {
            fs::write(root.join("binary file"), &before)?;
            fs::write(root.join("removed"), b"\0remove\xff")?;
            commit(root, "binary base")?;
        }
        fs::write(left.join("binary file"), &after)?;
        fs::write(left.join("created"), b"\0create\xff")?;
        fs::remove_file(left.join("removed"))?;
        git(left, &["add", "-A"])?;
        let args = ["diff", "--cached", "--binary"];
        let from_git = success(Git, left, &args, b"")?;
        let from_rgit = success(Rgit, left, &args, b"")?;
        assert!(
            from_git.windows(6).any(|line| line == b"delta "),
            "delta fixture"
        );
        assert!(
            from_rgit.windows(8).any(|line| line == b"literal "),
            "literal output"
        );
        for (consumer, patch) in [(Rgit, from_git), (Git, from_rgit)] {
            git(right, &["update-index", "--refresh"])?;
            success(consumer, right, &["apply", "--index", "--check"], &patch)?;
            success(consumer, right, &["apply", "--index"], &patch)?;
            assert_eq!(fs::read(right.join("binary file"))?, after);
            assert_eq!(fs::read(right.join("created"))?, b"\0create\xff");
            assert!(!right.join("removed").exists());
            assert_eq!(
                git(right, &["write-tree"])?.stdout,
                git(left, &["write-tree"])?.stdout
            );
            success(consumer, right, &["apply", "--index", "-R"], &patch)?;
            assert_eq!(fs::read(right.join("binary file"))?, before);
            assert_eq!(fs::read(right.join("removed"))?, b"\0remove\xff");
            assert!(!right.join("created").exists());
            git(right, &["fsck", "--strict"])?;
        }
        Ok(())
    })
}

#[test]
fn diff_algorithms_copy_and_rewrite_outputs_match_git() -> Result {
    matrix(|root, _| {
        let original: String = (0..30)
            .map(|i| format!("original {i:02} repeated words and original data\n"))
            .collect();
        let replacement: String = (0..30)
            .map(|i| format!("replaced {i:02} entirely different source material\n"))
            .collect();
        fs::write(root.join("rewrite"), &original)?;
        fs::write(root.join("source"), b"copied verbatim\n")?;
        fs::write(
            root.join("lines"),
            b"header\nalpha\nrepeat\nbeta\nrepeat\ngamma\nend\n",
        )?;
        commit(root, "old")?;
        fs::write(root.join("rewrite"), &replacement)?;
        fs::write(root.join("copy"), b"copied verbatim\n")?;
        fs::write(
            root.join("lines"),
            b"header\nbeta\nrepeat\nalpha\nrepeat\ngamma\nend\n",
        )?;
        commit(root, "new")?;
        for args in [
            &["diff", "--name-status", "-C", "HEAD^", "HEAD"][..],
            &[
                "diff",
                "--name-status",
                "--find-copies-harder",
                "HEAD^",
                "HEAD",
            ],
            &["diff", "--name-status", "-B", "HEAD^", "HEAD"],
            &["show", "--format=", "--name-status", "--find-copies-harder"],
            &[
                "log",
                "--max-count=1",
                "--format=",
                "--name-status",
                "--find-copies-harder",
            ],
            &["show", "--format=", "--name-status", "-B"],
            &["log", "--max-count=1", "--format=", "--name-status", "-B"],
        ] {
            let expected = success(Git, root, args, b"")?;
            let actual = success(Rgit, root, args, b"")?;
            assert_eq!(
                String::from_utf8(actual)?,
                String::from_utf8(expected)?,
                "{args:?}"
            );
        }
        // Each policy must generate an independently applicable script even
        // when several minimal alignments exist.
        for algorithm in ["myers", "minimal", "patience", "histogram"] {
            let option = format!("--diff-algorithm={algorithm}");
            let args = ["diff", &option, "HEAD^", "HEAD", "--", "lines"];
            let patch = success(Rgit, root, &args, b"")?;
            success(Git, root, &["apply", "--check", "-R"], &patch)?;
            git(root, &["config", "diff.algorithm", algorithm])?;
            assert_eq!(
                success(Rgit, root, &["diff", "HEAD^", "HEAD", "--", "lines"], b"")?,
                patch
            );
        }
        // A unique insertion has one alignment across all policies.
        fs::write(
            root.join("lines"),
            b"header\nbeta\nrepeat\nalpha\nrepeat\ngamma\ninsert\nend\n",
        )?;
        for option in [
            "--minimal",
            "--patience",
            "--histogram",
            "--diff-algorithm=myers",
        ] {
            let args = ["diff", option, "--", "lines"];
            assert_eq!(
                success(Rgit, root, &args, b"")?,
                success(Git, root, &args, b"")?
            );
        }
        Ok(())
    })
}

fn octopus_fixture(root: &Path, conflict: bool) -> Result {
    for (branch, file) in [
        ("one", "left"),
        ("two", if conflict { "left" } else { "right" }),
    ] {
        git(root, &["switch", "-qc", branch, "main"])?;
        fs::write(root.join(file), format!("{branch}\n"))?;
        commit(root, branch)?;
    }
    git(root, &["switch", "-q", "main"])?;
    fs::write(root.join("ours"), b"main\n")?;
    commit(root, "ours")?;
    Ok(())
}

#[test]
fn octopus_parent_order_and_conflict_refusal_match_git() -> Result {
    matrix(|left, right| {
        for root in [left, right] {
            octopus_fixture(root, false)?;
        }
        for (driver, root) in [(Git, left), (Rgit, right)] {
            success(driver, root, &["merge", "-m", "octopus", "one", "two"], b"")?;
            git(root, &["fsck", "--strict"])?;
        }
        let args = ["show", "-s", "--format=%T%n%P%n%B"];
        assert_eq!(git(left, &args)?.stdout, git(right, &args)?.stdout);
        Ok(())
    })?;
    matrix(|left, right| {
        for root in [left, right] {
            octopus_fixture(root, true)?;
        }
        let old = git(right, &["show-ref"])?.stdout;
        let index = fs::read(right.join(".git/index"))?;
        let reference = git_command(left)
            .args(["merge", "--no-edit", "one", "two"])
            .output()?;
        let result = run(Rgit, right, &["merge", "one", "two"], b"")?;
        assert!(!reference.status.success());
        assert_eq!(result.status.code(), reference.status.code());
        assert!(String::from_utf8_lossy(&result.stderr).contains("Simple merge did not work"));
        assert_eq!(fs::read(right.join(".git/index"))?, index);
        assert_eq!(git(right, &["show-ref"])?.stdout, old);
        assert!(!right.join("left").exists());
        assert!(!right.join(".git/rgit-integration").exists());
        Ok(())
    })
}

#[test]
fn directory_rename_modes_match_git_index_and_worktree() -> Result {
    for setting in [None, Some("false"), Some("true")] {
        for rename_ours in [false, true] {
            matrix(|left, right| {
                for root in [left, right] {
                    fs::create_dir(root.join("old"))?;
                    fs::write(root.join("old/anchor"), b"anchor\n")?;
                    commit(root, "directory before rename")?;
                    git(root, &["switch", "-qc", "topic"])?;
                    let (rename, add) = if rename_ours {
                        ("main", "topic")
                    } else {
                        ("topic", "main")
                    };
                    git(root, &["switch", "-q", rename])?;
                    git(root, &["mv", "old", "new"])?;
                    commit(root, "renamed")?;
                    git(root, &["switch", "-q", add])?;
                    fs::write(root.join("old/addition"), b"added\n")?;
                    commit(root, "added")?;
                    git(root, &["switch", "-q", "main"])?;
                    if let Some(value) = setting {
                        git(root, &["config", "merge.directoryRenames", value])?;
                    }
                }
                let expected = run(Git, left, &["merge", "-m", "join", "topic"], b"")?;
                let actual = run(Rgit, right, &["merge", "-m", "join", "topic"], b"")?;
                assert_eq!(
                    actual.status.code(),
                    expected.status.code(),
                    "{setting:?} {rename_ours}: {:?}",
                    actual.stderr
                );
                let args = ["ls-files", "--stage"];
                assert_eq!(git(right, &args)?.stdout, git(left, &args)?.stdout);
                for path in ["old/addition", "new/addition", "new/anchor"] {
                    assert_eq!(
                        fs::read(right.join(path)).ok(),
                        fs::read(left.join(path)).ok()
                    );
                }
                Ok(())
            })?;
        }
    }
    Ok(())
}

fn tar_member<'a>(mut tar: &'a [u8], name: &[u8]) -> Result<&'a [u8]> {
    while let Some((header, body)) = tar.split_at_checked(512) {
        if header.iter().all(|&byte| byte == 0) {
            break;
        }
        let size = std::str::from_utf8(&header[124..136])?.trim_matches(['\0', ' ']);
        let size = usize::from_str_radix(size, 8)?;
        let path = header[..100].split(|&byte| byte == 0).next();
        if path == Some(name) && header[156] == b'0' {
            return body
                .get(..size)
                .ok_or_else(|| "truncated tar member".into());
        }
        tar = body
            .get(size.div_ceil(512) * 512..)
            .ok_or("truncated tar archive")?;
    }
    Err(format!("missing tar member {}", String::from_utf8_lossy(name)).into())
}

fn utf16le(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

#[test]
fn attributes_round_trip_through_index_checkout_and_archive() -> Result {
    matrix(|left, right| {
        for (driver, root) in [(Git, left), (Rgit, right)] {
            fs::write(root.join(".gitattributes"), b"plain text eol=crlf\nwide text eol=crlf working-tree-encoding=UTF-16LE\nraw text=auto\n")?;
            fs::write(root.join("plain"), b"first\r\n")?;
            fs::write(root.join("wide"), utf16le("λ🚀\r\n"))?;
            fs::write(root.join("raw"), b"\0\r\n")?;
            success(driver, root, &["add", "-A"], b"")?;
            assert_eq!(git(root, &["show", ":plain"])?.stdout, b"first\n");
            assert_eq!(git(root, &["show", ":wide"])?.stdout, "λ🚀\n".as_bytes());
            assert_eq!(git(root, &["show", ":raw"])?.stdout, b"\0\r\n");
            git(root, &["commit", "-qm", "encoded"])?;
            fs::remove_file(root.join("wide"))?;
            success(driver, root, &["checkout", "--", "wide"], b"")?;
            assert_eq!(fs::read(root.join("wide"))?, utf16le("λ🚀\r\n"));
            assert!(success(driver, root, &["status", "--porcelain"], b"")?.is_empty());
            assert!(success(driver, root, &["diff"], b"")?.is_empty());
        }
        let archived = success(Rgit, right, &["archive", "--format=tar", "HEAD"], b"")?;
        let reference = success(Git, left, &["archive", "--format=tar", "HEAD"], b"")?;
        for member in [b"plain".as_slice(), b"raw", b"wide"] {
            assert_eq!(
                tar_member(&archived, member)?,
                tar_member(&reference, member)?
            );
        }
        fs::write(right.join("wide"), utf16le("edited 😀\r\n"))?;
        let patch = success(Rgit, right, &["diff"], b"")?;
        success(Rgit, right, &["apply", "-R"], &patch)?;
        assert_eq!(fs::read(right.join("wide"))?, utf16le("λ🚀\r\n"));
        fs::write(
            right.join(".gitattributes"),
            b"wide working-tree-encoding=UTF-16-UNKNOWN\n",
        )?;
        let index = fs::read(right.join(".git/index"))?;
        assert!(!run(Rgit, right, &["add", "wide"], b"")?.status.success());
        assert_eq!(fs::read(right.join(".git/index"))?, index);
        Ok(())
    })
}

#[cfg(debug_assertions)]
#[test]
fn binary_apply_and_octopus_resume_from_publication_cuts() -> Result {
    matrix(|left, right| {
        for root in [left, right] {
            fs::write(root.join("bin"), b"\0old")?;
            commit(root, "binary")?;
        }
        fs::write(left.join("bin"), b"\0new")?;
        let patch = success(Git, left, &["diff", "--binary"], b"")?;
        let interrupted = wave6_support::pipe(
            command(Rgit, right)
                .env("RGIT_FAILPOINT", "apply.worktree-published")
                .args(["apply", "--index"]),
            &patch,
        )?;
        assert!(!interrupted.status.success());
        assert_eq!(fs::read(right.join("bin"))?, b"\0new");
        assert_eq!(git(right, &["show", ":bin"])?.stdout, b"\0old");
        assert!(right.join(".git/rgit-apply").is_file());
        fs::remove_file(right.join(".git/rgit-apply-operation.lock"))?;
        fs::remove_file(right.join(".git/index.lock"))?;
        success(Rgit, right, &["apply"], b"")?;
        assert_eq!(git(right, &["show", ":bin"])?.stdout, b"\0new");
        git(right, &["commit", "-qm", "after apply"])?;

        octopus_fixture(right, false)?;
        let old = git(right, &["rev-parse", "HEAD"])?.stdout;
        let interrupted = command(Rgit, right)
            .env("RGIT_FAILPOINT", "integration.after-index")
            .args(["merge", "-m", "octopus", "one", "two"])
            .output()?;
        assert!(!interrupted.status.success());
        assert_eq!(git(right, &["rev-parse", "HEAD"])?.stdout, old);
        assert!(right.join(".git/rgit-integration").is_file());
        fs::remove_file(right.join(".git/worktrees.rgit.lock"))?;
        success(Rgit, right, &["merge", "--continue"], b"")?;
        let parents = git(right, &["show", "-s", "--format=%P"])?.stdout;
        assert_eq!(parents.split(|&byte| byte == b' ').count(), 3);
        assert!(!right.join(".git/rgit-integration").exists());
        git(right, &["fsck", "--strict"])?;
        Ok(())
    })
}

#[test]
fn native_apfs_binary_and_transformed_index_publication() -> Result {
    #[cfg(not(target_os = "macos"))]
    eprintln!("SKIP: native shared-mapping checks require macOS/APFS");
    #[cfg(target_os = "macos")]
    {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let df = Command::new("df").arg("-P").arg(root).output()?;
        assert!(df.status.success(), "{df:?}");
        let info = String::from_utf8(df.stdout)?;
        let device = info
            .lines()
            .nth(1)
            .and_then(|line| line.split_whitespace().next())
            .ok_or("missing APFS volume")?;
        let disk = Command::new("/usr/sbin/diskutil")
            .args(["info", "-plist", device])
            .output()?;
        if !disk.status.success()
            || !String::from_utf8(disk.stdout)?.contains("<string>apfs</string>")
        {
            eprintln!("SKIP: fixture volume {device} is not APFS");
            return Ok(());
        }
        if !init(root, "sha256", "reftable")? {
            return Ok(());
        }
        fs::write(root.join(".gitattributes"), b"mapped text eol=crlf\n")?;
        fs::write(root.join("mapped"), b"before\r\n")?;
        fs::write(root.join("binary"), b"\0before")?;
        commit(root, "before")?;
        fs::write(root.join("binary"), b"\0change")?;
        let patch = success(Git, root, &["diff", "--binary"], b"")?;
        git(root, &["checkout", "--", "binary"])?;
        octopus_fixture(root, false)?;
        fs::write(root.join("binary.patch"), patch)?;
        const SCRIPT: &str = r"
import mmap, os, subprocess, sys
root, rgit, phase = sys.argv[1:]
base = os.path.join(root, 'mapped')
binary = os.path.join(root, 'binary')
with open(base, 'r+b') as plain, open(binary, 'r+b') as blob:
    mapping = mmap.mmap(plain.fileno(), 0, access=mmap.ACCESS_WRITE)
    old_binary = mmap.mmap(blob.fileno(), 0, access=mmap.ACCESS_WRITE)
metadata = os.stat(base)
mapping[:6] = b'change'
os.utime(base, ns=(metadata.st_atime_ns, metadata.st_mtime_ns))
if phase == 'final-unmap':
    mapping.close()
    old_binary.close()
attempt = subprocess.run([rgit, '-C', root, 'merge', 'one', 'two'],
                         capture_output=True, timeout=30)
assert attempt.returncode != 0 and b'mapped' in attempt.stderr, attempt
assert not os.path.exists(os.path.join(root, 'left'))
assert not os.path.exists(os.path.join(root, '.git', 'rgit-integration'))
subprocess.run([rgit, '-C', root, 'add', 'mapped'], check=True, timeout=30)
subprocess.run([rgit, '-C', root, 'apply', '--index', 'binary.patch'], check=True, timeout=30)
if phase == 'live':
    assert mapping[:] == b'change\r\n'
    assert old_binary[:] == b'\0before'
    mapping.close()
    old_binary.close()
";
        for phase in ["live", "final-unmap"] {
            git(root, &["reset", "--hard", "HEAD"])?;
            let output = Command::new("python3")
                .args(["-I", "-c", SCRIPT])
                .arg(root)
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg(phase)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
                .env("GIT_CONFIG_COUNT", "0")
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
                .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
                .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
                .output()?;
            assert!(
                output.status.success(),
                "{phase}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(git(root, &["show", ":mapped"])?.stdout, b"change\n");
            assert_eq!(git(root, &["show", ":binary"])?.stdout, b"\0change");
            assert_eq!(fs::read(root.join("binary"))?, b"\0change");
            eprintln!("PASS: APFS {phase} binary apply and transformed add");
        }
    }
    Ok(())
}

#[test]
fn safecrlf_warns_or_refuses_the_same_mixed_endings_as_git() -> Result {
    matrix(|left, right| {
        for (driver, root) in [(Git, left), (Rgit, right)] {
            let args = ["add", "mixed"];
            git(root, &["config", "core.autocrlf", "true"])?;
            git(root, &["config", "core.safecrlf", "true"])?;
            fs::write(root.join("mixed"), b"lf\ncrlf\r\n")?;
            let index = fs::read(root.join(".git/index"))?;
            assert!(!run(driver, root, &args, b"")?.status.success());
            assert_eq!(fs::read(root.join(".git/index"))?, index);
            fs::write(root.join("tracked"), b"changed\n")?;
            let diff = run(driver, root, &["diff", "--quiet", "--", "tracked"], b"")?;
            assert_eq!(diff.status.code(), Some(1));
            assert!(String::from_utf8_lossy(&diff.stderr).contains("LF will be replaced by CRLF"));
            assert!(
                run(driver, root, &["status", "--porcelain"], b"")?
                    .stderr
                    .is_empty()
            );
            git(root, &["config", "core.safecrlf", "warn"])?;
            let warning = run(driver, root, &args, b"")?;
            assert!(warning.status.success());
            assert!(
                String::from_utf8_lossy(&warning.stderr).contains("LF will be replaced by CRLF")
            );
            assert_eq!(git(root, &["show", ":mixed"])?.stdout, b"lf\ncrlf\n");
            git(root, &["config", "core.autocrlf", "input"])?;
            git(root, &["config", "core.safecrlf", "false"])?;
            success(driver, root, &args, b"")?;
            assert_eq!(git(root, &["show", ":mixed"])?.stdout, b"lf\ncrlf\n");
        }
        Ok(())
    })
}
