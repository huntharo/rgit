//! Independent fixtures derived from the clean-room P0 refs catalog.
//! Compare mutations on separate histories and inspect both through C Git.
use std::{fs, path::Path};
use tempfile::{TempDir, tempdir};

use super::support::{Result, git, git_command, rgit, same};

const MATRIX: [(&str, &str); 4] = [
    ("sha1", "files"),
    ("sha256", "files"),
    ("sha1", "reftable"),
    ("sha256", "reftable"),
];

fn repo(hash: &str, backend: &str) -> Result<TempDir> {
    let dir = tempdir()?;
    git(
        dir.path(),
        &[
            "init",
            "-b",
            "main",
            &format!("--object-format={hash}"),
            &format!("--ref-format={backend}"),
        ],
    )?;
    git(dir.path(), &["commit", "--allow-empty", "-m", "base"])?;
    Ok(dir)
}

fn history(root: &Path) -> Result {
    for subject in ["middle", "tip"] {
        git(root, &["commit", "--allow-empty", "-m", subject])?;
    }
    Ok(())
}

fn change(control: &Path, actual: &Path, args: &[&str]) -> Result {
    let expected = git(control, args)?;
    let output = rgit(actual, args)?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, expected.stdout, "{args:?}");
    assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
    Ok(())
}

fn rejected(root: &Path, args: &[&str]) -> Result {
    let expected = git_command(root).args(args).output()?;
    assert!(!expected.status.success(), "{args:?}");
    let output = rgit(root, args)?;
    assert_eq!(
        output.status.code(),
        expected.status.code(),
        "{args:?}: {output:?} vs {expected:?}"
    );
    assert_eq!(output.stdout, expected.stdout, "{args:?}");
    if args[0] == "symbolic-ref" || args[0] == "reflog" {
        assert_eq!(output.stderr, expected.stderr, "{args:?}");
    }
    assert_eq!(
        output.stderr.is_empty(),
        expected.stderr.is_empty(),
        "{args:?}"
    );
    Ok(())
}

// upstream=t0600
// upstream=t0610
#[test]
fn prefix_conflicts_preserve_packed_and_loose_names() -> Result {
    for (hash, backend) in MATRIX {
        let dir = repo(hash, backend)?;
        let root = dir.path();
        git(root, &["branch", "topic/deep"])?;
        for packed in [false, true] {
            if packed {
                git(root, &["pack-refs", "--all"])?;
            }
            let before = git(root, &["show-ref"])?.stdout;
            for name in ["refs/heads/main/deep", "refs/heads/topic"] {
                rejected(root, &["update-ref", name, "HEAD"])?;
            }
            assert_eq!(git(root, &["show-ref"])?.stdout, before);
            same(root, &["for-each-ref", "--format=%(refname):%(objectname)"])?;
        }
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

// upstream=t0601
// upstream=t1463
#[test]
fn packing_selects_refs_and_preserves_loose_overrides() -> Result {
    for (hash, backend) in MATRIX {
        let left = repo(hash, backend)?;
        let right = repo(hash, backend)?;
        let (control, actual) = (left.path(), right.path());
        for root in [control, actual] {
            git(root, &["branch", "keep"])?;
            git(root, &["tag", "marker"])?;
            git(
                root,
                &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
            )?;
        }
        let optimize = git_command(control)
            .args(["refs", "optimize", "-h"])
            .output()?;
        let native = String::from_utf8_lossy(&optimize.stdout).contains("refs optimize");
        for args in [
            &["pack-refs", "--auto"][..],
            &["pack-refs"],
            &["refs", "optimize", "--all", "--no-prune"],
            &["pack-refs", "--all", "--exclude=refs/heads/keep"],
            &["refs", "optimize", "--include", "refs/heads/k*", "--prune"],
            &[
                "refs",
                "optimize",
                "--all",
                "--exclude=refs/heads/main",
                "--no-exclude",
            ],
        ] {
            if args[0] == "refs" && !native {
                // Older C Git only exposes the equivalent pack-refs spelling.
                git(control, &[&["pack-refs"][..], &args[2..]].concat())?;
                assert!(rgit(actual, args)?.status.success());
            } else {
                change(control, actual, args)?;
            }
            assert_eq!(
                git(control, &["show-ref"])?.stdout,
                git(actual, &["show-ref"])?.stdout,
                "{args:?}"
            );
            if backend == "files" {
                for file in [
                    "packed-refs",
                    "refs/heads/keep",
                    "refs/heads/main",
                    "refs/heads/alias",
                    "refs/tags/marker",
                ] {
                    let read = |root: &Path| fs::read(root.join(".git").join(file)).ok();
                    assert_eq!(read(control), read(actual), "{file} after {args:?}");
                }
            }
            if args.contains(&"--no-prune") {
                for root in [control, actual] {
                    git(root, &["commit", "--allow-empty", "-m", "new"])?;
                    git(root, &["update-ref", "refs/heads/keep", "HEAD"])?;
                }
            }
        }
        git(actual, &["fsck", "--strict"])?;
    }
    Ok(())
}

// upstream=t0613
#[test]
fn reftable_write_options_are_checked_before_publication() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = repo(hash, "reftable")?;
        let root = dir.path();
        let list = root.join(".git/reftable/tables.list");
        // C Git coalesces small layers automatically. Force a real
        // compaction, independent of the version's size heuristic.
        for n in 0..32 {
            git(root, &["branch", &format!("side-{n}")])?;
            if fs::read_to_string(&list)?.lines().count() > 1 {
                break;
            }
        }
        assert!(fs::read_to_string(&list)?.lines().count() > 1);
        let before = fs::read(&list)?;
        for option in [
            "reftable.blockSize=50",
            "reftable.blockSize=16777216",
            "reftable.restartInterval=65536",
        ] {
            rejected(root, &["-c", option, "pack-refs"])?;
            assert_eq!(fs::read(&list)?, before);
        }
        let refs = git(root, &["show-ref"])?.stdout;
        let result = rgit(root, &["-c", "reftable.blockSize=1024", "pack-refs"])?;
        assert!(result.status.success(), "{result:?}");
        assert_eq!(fs::read_to_string(list)?.lines().count(), 1);
        assert_eq!(git(root, &["show-ref"])?.stdout, refs);
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

// upstream=t1401
#[test]
fn symbolic_chains_dangling_targets_and_cycles() -> Result {
    for (hash, backend) in MATRIX {
        let dir = repo(hash, backend)?;
        let root = dir.path();
        let (a, b) = ("refs/heads/alias", "refs/heads/link");
        git(root, &["symbolic-ref", a, b])?;
        for target in ["refs/heads/main", "refs/heads/absent", a] {
            git(root, &["symbolic-ref", b, target])?;
            same(root, &["symbolic-ref", "--no-recurse", a])?;
            same(root, &["symbolic-ref", "--short", a])?;
            same(root, &["symbolic-ref", "-q", a])?;
            same(root, &["for-each-ref", "--format=%(refname)"])?;
        }
        rejected(root, &["symbolic-ref", "-q", a])?;
        rejected(root, &["symbolic-ref", "-d", "HEAD"])?;
        rejected(root, &["symbolic-ref", "-q", "refs/heads/main"])?;
    }
    Ok(())
}

// upstream=t1402
// upstream=t1430
#[test]
fn reference_syntax_and_invalid_updates() -> Result {
    for (hash, backend) in MATRIX {
        let dir = repo(hash, backend)?;
        let root = dir.path();
        for args in [
            &["--branch", "HEAD"][..],
            &["--branch", "-topic"],
            &["--branch", "team/topic"],
            &["--normalize", "///refs//heads///topic"],
            &["--normalize", "refs/heads/"],
            &["--allow-onelevel", "@"],
            &["--allow-onelevel", "--no-allow-onelevel", "branch"],
            &["--refspec-pattern", "refs/*/topic"],
            &["--refspec-pattern", "refs/*/*"],
            &["refs/heads/.hidden"],
            &["refs/heads/topic.lock/sub"],
            &["refs/heads/x@{2}"],
        ] {
            same(root, &[&["check-ref-format"][..], args].concat())?;
        }
        let before = git(root, &["show-ref"])?.stdout;
        for name in [
            "refs/heads/x..y",
            "refs/heads/with space",
            "refs/heads/x.lock",
            "refs/heads/x@{1}",
        ] {
            rejected(root, &["update-ref", name, "HEAD"])?;
        }
        assert_eq!(git(root, &["show-ref"])?.stdout, before);
    }
    Ok(())
}

// upstream=t1410
#[test]
fn delete_rewrite_and_expire_reflogs() -> Result {
    for (hash, backend) in MATRIX {
        let left = repo(hash, backend)?;
        let right = repo(hash, backend)?;
        let (control, actual) = (left.path(), right.path());
        for root in [control, actual] {
            history(root)?;
        }
        rejected(actual, &["reflog", "delete", "HEAD"])?;
        rejected(actual, &["reflog", "delete", "missing@{0}"])?;
        for args in [
            &["reflog", "delete", "--verbose", "--dry-run", "HEAD@{1}"][..],
            &["reflog", "delete", "--rewrite", "HEAD@{1}"],
            &["reflog", "delete", "--updateref", "main@{0}"],
            &[
                "reflog",
                "expire",
                "--expire=never",
                "--expire-unreachable=never",
                "--all",
            ],
            &["reflog", "expire", "--expire=all", "HEAD"],
        ] {
            change(control, actual, args)?;
            for query in [
                &["show-ref"][..],
                &["reflog", "show", "HEAD"],
                &["reflog", "show", "main"],
            ] {
                assert_eq!(
                    git(control, query)?.stdout,
                    git(actual, query)?.stdout,
                    "{query:?} after {args:?}"
                );
            }
            same(actual, &["reflog", "show", "HEAD"])?;
            if backend == "files" {
                assert_eq!(
                    fs::read(control.join(".git/logs/HEAD"))?,
                    fs::read(actual.join(".git/logs/HEAD"))?
                );
            }
        }
        git(actual, &["fsck", "--strict"])?;
    }
    Ok(())
}

// upstream=t1414
#[test]
fn reflog_walk_keeps_repeated_tips_and_selector_offsets() -> Result {
    for (hash, backend) in MATRIX {
        let dir = repo(hash, backend)?;
        let root = dir.path();
        history(root)?;
        git(root, &["reset", "--soft", "HEAD~1"])?;
        same(root, &["log", "-g", "--format=%gd %gs %H %s"])?;
        same(
            root,
            &["log", "-g", "-1", "--date=unix", "--format=%gd %gn %ge %gs"],
        )?;
        same(root, &["log", "-g", "-1"])?;
        same(
            root,
            &[
                "log",
                "--walk-reflogs",
                "--no-merges",
                "--format=%gD %gd %gs",
                "refs/heads/main",
            ],
        )?;
        same(root, &["log", "-g", "-n", "2", "--oneline", "HEAD@{1}"])?;
        same(root, &["reflog", "show", "--format=%gd %gs %h", "main"])?;
    }
    Ok(())
}

// upstream=t3211
#[test]
fn peel_tags_outside_tag_namespace_before_and_after_packing() -> Result {
    for (hash, backend) in MATRIX {
        let dir = repo(hash, backend)?;
        let root = dir.path();
        git(root, &["tag", "light"])?;
        git(root, &["tag", "-m", "inner", "inner"])?;
        git(root, &["tag", "-m", "outer", "outer", "inner"])?;
        git(
            root,
            &["update-ref", "refs/custom/release", "refs/tags/outer"],
        )?;
        git(root, &["update-ref", "refs/custom/tree", "HEAD^{tree}"])?;
        same(root, &["show-ref", "-d"])?;
        let before = git(root, &["show-ref", "-d"])?.stdout;
        let result = rgit(root, &["pack-refs", "--all"])?;
        assert!(result.status.success(), "{result:?}");
        assert_eq!(git(root, &["show-ref", "-d"])?.stdout, before);
        same(root, &["show-ref", "--dereference"])?;
    }
    Ok(())
}

// upstream=t6301
#[test]
fn formatting_errors_and_broken_refs() -> Result {
    for (hash, backend) in MATRIX {
        let dir = repo(hash, backend)?;
        let root = dir.path();
        for format in [
            "%(missing)",
            "%(refname:bad)",
            "%(end)",
            "%(if)",
            "%(refname",
        ] {
            rejected(root, &["for-each-ref", &format!("--format={format}")])?;
        }
        same(
            root,
            &[
                "for-each-ref",
                "--format=%(if)%(HEAD)%(then)current%(else)other%(end) %(refname:short)",
            ],
        )?;
        if backend == "files" {
            let heads = root.join(".git/refs/heads");
            fs::write(heads.join("broken"), b"bad data\n")?;
            fs::copy(heads.join("main"), heads.join("bad..name"))?;
            let expected = git(root, &["for-each-ref"])?;
            let actual = rgit(root, &["for-each-ref"])?;
            assert!(actual.status.success(), "{actual:?}");
            assert_eq!(actual.stdout, expected.stdout);
            assert_eq!(actual.stderr, expected.stderr);
        }
    }
    Ok(())
}

// upstream=t1410
// upstream=t0610
#[test]
fn foreign_locks_and_interrupted_deletion_keep_the_old_snapshot() -> Result {
    for (hash, backend) in MATRIX {
        let dir = repo(hash, backend)?;
        let root = dir.path();
        history(root)?;
        let query = ["reflog", "show", "main"];
        let before = git(root, &query)?.stdout;
        let args = ["reflog", "delete", "--rewrite", "main@{1}"];
        let lock = root.join(if backend == "files" {
            ".git/logs/refs/heads/main.lock"
        } else {
            ".git/reftable/tables.list.lock"
        });
        fs::write(&lock, b"other writer")?;
        assert!(!rgit(root, &args)?.status.success());
        assert_eq!(fs::read(&lock)?, b"other writer");
        fs::remove_file(&lock)?;
        assert_eq!(git(root, &query)?.stdout, before);
        #[cfg(debug_assertions)]
        {
            let point = "reflog-expire.before-publish";
            let output = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(root)
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
                .env("RGIT_FAILPOINT", point)
                .output()?;
            crate::lifecycle_support::crash::expect_abort(&output, point)?;
            assert_eq!(git(root, &query)?.stdout, before);
            // Only the aborted child could have created these in the private fixture.
            if backend == "files" {
                fs::remove_file(lock)?;
                fs::remove_file(root.join(".git/refs/heads/main.lock"))?;
            } else {
                for file in fs::read_dir(root.join(".git/reftable"))? {
                    let file = file?;
                    if file.path().extension().is_some_and(|ext| ext == "lock") {
                        fs::remove_file(file.path())?;
                    }
                }
            }
        }
        assert!(rgit(root, &args)?.status.success());
        let after = git(root, &query)?.stdout;
        assert_ne!(after, before);
        assert!(!String::from_utf8(after)?.contains("middle"));
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

// upstream=t1410
#[cfg(target_os = "macos")]
#[test]
fn apfs_delete_replaces_the_mapped_log_snapshot() -> Result {
    use std::process::Command;
    for backend in ["files", "reftable"] {
        for phase in ["live", "final-unmap"] {
            let dir = repo("sha256", backend)?;
            let root = dir.path();
            let volume = Command::new("df").arg("-P").arg(root).output()?;
            let output = String::from_utf8(volume.stdout)?;
            let device = output
                .lines()
                .nth(1)
                .and_then(|line| line.split_whitespace().next())
                .ok_or("missing device")?;
            let info = Command::new("/usr/sbin/diskutil")
                .args(["info", "-plist", device])
                .output()?;
            if !String::from_utf8(info.stdout)?.contains("<string>apfs</string>") {
                eprintln!("SKIP: {device} is not a verified APFS volume");
                return Ok(());
            }
            history(root)?;
            let path = root.join(if backend == "files" {
                ".git/logs/HEAD"
            } else {
                ".git/reftable/tables.list"
            });
            let script = r"
import mmap, subprocess, sys
path, phase, exe, repo = sys.argv[1:]
with open(path, 'r+b') as source:
    view = mmap.mmap(source.fileno(), 0, access=mmap.ACCESS_WRITE)
    image = view[:]
    view[:1] = image[:1]
if phase == 'final-unmap':
    view.close()
subprocess.run([exe, '-C', repo, 'reflog', 'delete', 'HEAD@{1}'], check=True, timeout=30)
if phase == 'live':
    assert view[:] == image
    view.close()
";
            let result = Command::new("python3")
                .args(["-I", "-c", script])
                .arg(path)
                .arg(phase)
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg(root)
                .output()?;
            assert!(result.status.success(), "{result:?}");
            let rows = String::from_utf8(git(root, &["reflog", "show", "--format=%gs"])?.stdout)?;
            assert_eq!(rows, "commit: tip\ncommit (initial): base\n");
        }
    }
    Ok(())
}
