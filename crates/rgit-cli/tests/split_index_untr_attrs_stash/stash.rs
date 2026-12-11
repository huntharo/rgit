//! Black-box stash parity against C Git: `stash branch`, `apply/pop --index`
//! and `push --keep-index` across SHA-1/SHA-256 and files/reftable, plus
//! crash recovery and the native APFS mapped-write gate for `stash branch`.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const MATRIX: [(&str, &str); 4] = [
    ("sha1", "files"),
    ("sha1", "reftable"),
    ("sha256", "files"),
    ("sha256", "reftable"),
];

fn isolate(command: &mut Command, root: &Path) {
    command
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_COUNT", "0")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .env_remove("RGIT_FAILPOINT")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES");
}

fn git_raw(root: &Path, args: &[&str]) -> Result<Output> {
    let mut command = Command::new("git");
    isolate(&mut command, root);
    Ok(command.args(args).output()?)
}

fn git(root: &Path, args: &[&str]) -> Result<Output> {
    let out = git_raw(root, args)?;
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out)
}

fn rgit_command(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    isolate(&mut command, root);
    command.arg("-C").arg(root).args(args);
    command
}

fn rgit_raw(root: &Path, args: &[&str]) -> Result<Output> {
    Ok(rgit_command(root, args).output()?)
}

fn rgit(root: &Path, args: &[&str]) -> Result<Output> {
    let out = rgit_raw(root, args)?;
    assert!(
        out.status.success(),
        "rgit {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out)
}

fn fixture(hash: &str, backend: &str) -> Result<Option<tempfile::TempDir>> {
    let tmp = tempfile::tempdir()?;
    let out = git_raw(
        tmp.path(),
        &[
            "init",
            "-q",
            "-b",
            "main",
            &format!("--object-format={hash}"),
            &format!("--ref-format={backend}"),
        ],
    )?;
    if !out.status.success() {
        if std::env::var_os("CI").is_none()
            && String::from_utf8_lossy(&out.stderr).contains("unknown option")
        {
            eprintln!("SKIP C Git lacks --ref-format for {hash}/{backend}");
            return Ok(None);
        }
        return Err(format!("{hash}/{backend}: {out:?}").into());
    }
    let root = tmp.path();
    for (name, text) in [
        ("a", "a\n"),
        ("b", "b\n"),
        ("c", "c\n"),
        ("d", "d\n"),
        ("e", "e\n"),
    ] {
        fs::write(root.join(name), text)?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "init"])?;
    Ok(Some(tmp))
}

/// Staged, unstaged, added, deleted and untracked changes.
fn dirty(root: &Path) -> Result {
    fs::write(root.join("a"), "A\n")?;
    git(root, &["add", "a"])?;
    fs::write(root.join("a"), "AA\n")?;
    fs::write(root.join("b"), "B\n")?;
    fs::write(root.join("n"), "new\n")?;
    git(root, &["add", "n"])?;
    git(root, &["rm", "-q", "c"])?;
    fs::write(root.join("u"), "U\n")?;
    Ok(())
}

/// The stash entry a fresh process sees, then moves `main` past its base.
fn stash_and_advance(root: &Path) -> Result {
    dirty(root)?;
    git(root, &["stash", "push", "-q", "-u"])?;
    fs::write(root.join("d"), "d2\n")?;
    git(root, &["commit", "-qam", "advance"])?;
    Ok(())
}

fn reset(root: &Path) -> Result {
    git(root, &["reset", "-q", "--hard"])?;
    git(root, &["clean", "-qfd"])?;
    Ok(())
}

fn files(root: &Path, dir: &Path, rows: &mut Vec<Vec<u8>>) -> Result {
    let mut entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        if path == root.join(".git") {
            continue;
        }
        if entry.file_type()?.is_dir() {
            files(root, &path, rows)?;
        } else {
            let name = path.strip_prefix(root)?.to_string_lossy().into_owned();
            rows.push([name.as_bytes(), b"\0", &fs::read(&path)?].concat());
        }
    }
    Ok(())
}

/// Repository state as C Git reports it, plus every worktree file's bytes.
fn observe(root: &Path) -> Result<Vec<Vec<u8>>> {
    let mut rows = Vec::new();
    for args in [
        &["status", "--porcelain", "--untracked-files=all"][..],
        &["ls-files", "-s"],
        &["stash", "list"],
        &["rev-parse", "--symbolic-full-name", "HEAD"],
        &["rev-parse", "HEAD"],
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads",
        ],
    ] {
        rows.push(git(root, args)?.stdout);
    }
    files(root, root, &mut rows)?;
    Ok(rows)
}

fn assert_same(control: &Path, native: &Path, label: &str) -> Result {
    let (expected, actual) = (observe(control)?, observe(native)?);
    assert_eq!(
        expected
            .iter()
            .map(|row| String::from_utf8_lossy(row).into_owned())
            .collect::<Vec<_>>(),
        actual
            .iter()
            .map(|row| String::from_utf8_lossy(row).into_owned())
            .collect::<Vec<_>>(),
        "{label}"
    );
    Ok(())
}

fn last_line(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .last()
        .unwrap_or_default()
        .to_owned()
}

fn locks(dir: &Path, found: &mut Vec<String>) -> Result {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            locks(&entry.path(), found)?;
        } else if entry.file_name().to_string_lossy().ends_with(".lock") {
            // Compare suffixes with `/` on every platform.
            found.push(entry.path().display().to_string().replace('\\', "/"));
        }
    }
    Ok(())
}

#[test]
fn stash_branch_matches_git_across_formats_and_tools() -> Result {
    for (hash, backend) in MATRIX {
        let label = format!("{hash}/{backend}");
        let (Some(control), Some(native)) = (fixture(hash, backend)?, fixture(hash, backend)?)
        else {
            continue;
        };
        let (control, native) = (control.path(), native.path());
        for root in [control, native] {
            stash_and_advance(root)?;
            // An unrelated local edit is carried onto the new branch.
            fs::write(root.join("e"), "local e\n")?;
        }
        let expected = git(control, &["stash", "branch", "feat"])?;
        let actual = rgit(native, &["stash", "branch", "feat"])?;
        assert_eq!(last_line(&actual), last_line(&expected), "{label}");
        assert!(last_line(&actual).starts_with("Dropped refs/stash@{0} ("));
        assert!(
            String::from_utf8_lossy(&actual.stderr).contains("Switched to a new branch 'feat'"),
            "{label}"
        );
        assert_same(control, native, &label)?;
        assert_eq!(fs::read(native.join("u"))?, b"U\n");
        assert_eq!(fs::read(native.join("d"))?, b"d\n");
        git(native, &["fsck", "--strict"])?;

        // Selecting an older entry drops only that entry, named as given.
        for root in [control, native] {
            git(root, &["switch", "-q", "-f", "main"])?;
            git(root, &["clean", "-qfd"])?;
            for text in ["one\n", "two\n"] {
                fs::write(root.join("b"), text)?;
                git(root, &["stash", "push", "-q"])?;
            }
        }
        let expected = git(control, &["stash", "branch", "older", "stash@{1}"])?;
        let actual = rgit(native, &["stash", "branch", "older", "stash@{1}"])?;
        assert_eq!(last_line(&actual), last_line(&expected), "{label}");
        assert!(last_line(&actual).starts_with("Dropped stash@{1} ("));
        assert_same(control, native, &label)?;

        // Entries written by each tool are branched by the other.
        for root in [control, native] {
            git(root, &["switch", "-q", "-f", "main"])?;
            git(root, &["clean", "-qfd"])?;
            git(root, &["stash", "clear"])?;
            dirty(root)?;
        }
        rgit(control, &["stash", "push", "-u", "-m", "interop"])?;
        git(native, &["stash", "push", "-q", "-u", "-m", "interop"])?;
        git(control, &["stash", "branch", "cross"])?;
        rgit(native, &["stash", "branch", "cross"])?;
        assert_same(control, native, &label)?;
        git(control, &["fsck", "--strict"])?;
        git(native, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn stash_branch_refuses_before_the_first_write() -> Result {
    for (hash, backend) in MATRIX {
        let label = format!("{hash}/{backend}");
        let (Some(control), Some(native)) = (fixture(hash, backend)?, fixture(hash, backend)?)
        else {
            continue;
        };
        let (control, native) = (control.path(), native.path());
        for root in [control, native] {
            stash_and_advance(root)?;
            git(root, &["branch", "exists"])?;
        }

        // An existing branch: identical diagnostic and exit code.
        let expected = git_raw(control, &["stash", "branch", "exists"])?;
        let before = observe(native)?;
        let actual = rgit_raw(native, &["stash", "branch", "exists"])?;
        assert_eq!(actual.status.code(), expected.status.code(), "{label}");
        assert_eq!(actual.stderr, expected.stderr, "{label}");
        assert_eq!(observe(native)?, before, "{label}");

        // A missing entry.
        let actual = rgit_raw(native, &["stash", "branch", "gone", "stash@{4}"])?;
        assert_eq!(actual.status.code(), Some(128), "{label}");
        assert_eq!(observe(native)?, before, "{label}");

        // Local changes to a path the entry records. C Git creates the
        // branch and then fails to apply; rgit refuses before writing.
        fs::write(native.join("a"), "local a\n")?;
        let before = observe(native)?;
        let actual = rgit_raw(native, &["stash", "branch", "dirty"])?;
        assert_eq!(actual.status.code(), Some(128), "{label}");
        assert!(
            String::from_utf8_lossy(&actual.stderr).contains("local changes"),
            "{label}: {actual:?}"
        );
        assert_eq!(observe(native)?, before, "{label}");
        git(native, &["checkout", "--", "a"])?;

        // Local changes the checkout itself would overwrite: both refuse.
        for root in [control, native] {
            fs::write(root.join("d"), "local d\n")?;
        }
        let expected = git_raw(control, &["stash", "branch", "blocked"])?;
        assert!(!expected.status.success(), "{label}");
        let before = observe(native)?;
        let actual = rgit_raw(native, &["stash", "branch", "blocked"])?;
        assert_eq!(actual.status.code(), Some(128), "{label}");
        assert_eq!(observe(native)?, before, "{label}");
        assert_same(control, native, &label)?;

        // Another writer's index lock refuses the command and is preserved.
        git(native, &["checkout", "--", "d"])?;
        let before = observe(native)?;
        fs::write(native.join(".git/index.lock"), b"held")?;
        let actual = rgit_raw(native, &["stash", "branch", "locked"])?;
        assert_eq!(actual.status.code(), Some(128), "{label}");
        assert_eq!(fs::read(native.join(".git/index.lock"))?, b"held");
        fs::remove_file(native.join(".git/index.lock"))?;
        assert_eq!(observe(native)?, before, "{label}");
        assert!(
            git(native, &["branch", "--list", "locked"])?
                .stdout
                .is_empty()
        );
    }
    Ok(())
}

#[test]
fn stash_apply_and_pop_index_match_git() -> Result {
    for (hash, backend) in MATRIX {
        let label = format!("{hash}/{backend}");
        let (Some(control), Some(native)) = (fixture(hash, backend)?, fixture(hash, backend)?)
        else {
            continue;
        };
        let (control, native) = (control.path(), native.path());
        for root in [control, native] {
            dirty(root)?;
            git(root, &["stash", "push", "-q", "-u"])?;
        }
        git(control, &["stash", "apply", "--index"])?;
        rgit(native, &["stash", "apply", "--index"])?;
        assert_same(control, native, &label)?;
        assert!(
            String::from_utf8_lossy(&git(native, &["status", "--porcelain"])?.stdout)
                .contains("MM a")
        );

        // Without --index the staged state is not restored.
        for root in [control, native] {
            reset(root)?;
        }
        git(control, &["stash", "apply"])?;
        rgit(native, &["stash", "apply"])?;
        assert_same(control, native, &label)?;

        for root in [control, native] {
            reset(root)?;
        }
        let expected = git(control, &["stash", "pop", "--index"])?;
        let actual = rgit(native, &["stash", "pop", "--index"])?;
        assert_eq!(last_line(&actual), last_line(&expected), "{label}");
        assert_same(control, native, &label)?;

        // A staged-only entry.
        for root in [control, native] {
            reset(root)?;
            fs::write(root.join("b"), "staged b\n")?;
            git(root, &["add", "b"])?;
            git(root, &["stash", "push", "-q"])?;
        }
        git(control, &["stash", "apply", "--index"])?;
        rgit(native, &["stash", "apply", "--index", "stash@{0}"])?;
        assert_same(control, native, &label)?;

        // Staged changes that cannot be reinstated refuse the application.
        for root in [control, native] {
            reset(root)?;
            fs::write(root.join("b"), "other staged\n")?;
            git(root, &["add", "b"])?;
        }
        let expected = git_raw(control, &["stash", "pop", "--index"])?;
        let before = observe(native)?;
        let actual = rgit_raw(native, &["stash", "pop", "--index"])?;
        assert_eq!(actual.status.code(), expected.status.code(), "{label}");
        let message = "conflicts in index. Try without --index.";
        assert!(String::from_utf8_lossy(&expected.stderr).contains(message));
        assert!(
            String::from_utf8_lossy(&actual.stderr).contains(message),
            "{label}: {actual:?}"
        );
        assert_eq!(observe(native)?, before, "{label}");
        assert_same(control, native, &label)?;

        // C Git reinstates the index of an entry rgit wrote, and vice versa.
        for root in [control, native] {
            reset(root)?;
            git(root, &["stash", "clear"])?;
            dirty(root)?;
        }
        rgit(control, &["stash", "push", "-u"])?;
        git(native, &["stash", "push", "-q", "-u"])?;
        git(control, &["stash", "pop", "--index"])?;
        rgit(native, &["stash", "pop", "--index"])?;
        assert_same(control, native, &label)?;
        git(native, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn stash_keep_index_matches_git() -> Result {
    for (hash, backend) in MATRIX {
        let label = format!("{hash}/{backend}");
        let (Some(control), Some(native)) = (fixture(hash, backend)?, fixture(hash, backend)?)
        else {
            continue;
        };
        let (control, native) = (control.path(), native.path());
        for root in [control, native] {
            dirty(root)?;
            // Staged, then deleted in the worktree: restored from the index.
            fs::write(root.join("e"), "staged e\n")?;
            git(root, &["add", "e"])?;
            fs::remove_file(root.join("e"))?;
        }
        let args = ["stash", "push", "-k", "-u", "-m", "keep"];
        let expected = git(control, &args)?;
        let actual = rgit(native, &args)?;
        assert_eq!(actual.stdout, expected.stdout, "{label}");
        assert_same(control, native, &label)?;
        assert_eq!(fs::read(native.join("a"))?, b"A\n");
        assert_eq!(fs::read(native.join("e"))?, b"staged e\n");
        assert!(!native.join("u").exists());
        for revision in ["stash^{tree}", "stash^2^{tree}", "stash^3^{tree}"] {
            assert_eq!(
                git(native, &["rev-parse", revision])?.stdout,
                git(control, &["rev-parse", revision])?.stdout,
                "{label} {revision}"
            );
        }

        // Each tool restores the other's keep-index entry with its index.
        for root in [control, native] {
            reset(root)?;
        }
        git(native, &["stash", "pop", "--index"])?;
        rgit(control, &["stash", "pop", "--index"])?;
        assert_same(control, native, &label)?;

        // `save -k`, and the last of -k/--no-keep-index wins.
        // Distinct content per entry: C Git does not log a second entry
        // whose commit (fixed dates, same trees) equals the current tip.
        for (round, args) in [
            &["stash", "save", "-k", "saved"][..],
            &["stash", "push", "-k", "--no-keep-index"],
            &["stash", "push", "--no-keep-index", "-k"],
            &["stash", "--keep-index"],
        ]
        .into_iter()
        .enumerate()
        {
            for root in [control, native] {
                reset(root)?;
                fs::write(root.join("a"), format!("X{round}\n"))?;
                git(root, &["add", "a"])?;
                fs::write(root.join("a"), format!("XX{round}\n"))?;
            }
            let expected = git(control, args)?;
            let actual = rgit(native, args)?;
            assert_eq!(actual.stdout, expected.stdout, "{label} {args:?}");
            assert_same(control, native, &format!("{label} {args:?}"))?;
        }
        git(native, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(debug_assertions)]
fn aborted(out: &Output) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        out.status.signal() == Some(6)
    }
    #[cfg(not(unix))]
    {
        !out.status.success() && out.status.code() != Some(128)
    }
}

#[cfg(debug_assertions)]
#[test]
fn stash_branch_interruptions_keep_the_entry_until_applied() -> Result {
    for (hash, backend) in MATRIX {
        let Some(control) = fixture(hash, backend)? else {
            continue;
        };
        let control = control.path();
        stash_and_advance(control)?;
        git(control, &["stash", "branch", "feat"])?;
        for (point, action) in [
            ("stash.branch-before-apply", "abort"),
            ("stash.branch-before-apply", "error"),
            ("stash.branch-before-drop", "abort"),
            ("stash.before-drop", "abort"),
        ] {
            let label = format!("{hash}/{backend} {point}:{action}");
            let Some(native) = fixture(hash, backend)? else {
                continue;
            };
            let native = native.path();
            stash_and_advance(native)?;
            let list = git(native, &["stash", "list"])?.stdout;
            let base = git(native, &["rev-parse", "stash^1"])?.stdout;
            let out = rgit_command(native, &["stash", "branch", "feat"])
                .env("RGIT_FAILPOINT", format!("{point}:{action}"))
                .output()?;
            if action == "abort" {
                assert!(aborted(&out), "{label}: {out:?}");
            } else {
                assert_eq!(out.status.code(), Some(128), "{label}");
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert!(
                    stderr.contains(point) && stderr.contains("the entry is kept"),
                    "{label}: {stderr}"
                );
            }
            // Only the interrupted drop holds locks: the stash ref, its log
            // and packed-refs, or the reftable list. Remove them as an
            // operator would after confirming the writer is gone.
            let mut held = Vec::new();
            locks(&native.join(".git"), &mut held)?;
            if point == "stash.before-drop" {
                assert!(!held.is_empty(), "{label}");
                for lock in &held {
                    assert!(
                        [
                            "refs/stash.lock",
                            "logs/refs/stash.lock",
                            "packed-refs.lock",
                            "tables.list.lock",
                            ".ref.lock",
                        ]
                        .iter()
                        .any(|name| lock.ends_with(name)),
                        "{label}: {lock}"
                    );
                    fs::remove_file(lock)?;
                }
            } else {
                assert!(held.is_empty(), "{label}: {held:?}");
            }
            // A fresh process sees the branch checked out at the stash base
            // and the entry still listed.
            assert_eq!(git(native, &["stash", "list"])?.stdout, list, "{label}");
            assert_eq!(
                git(native, &["rev-parse", "--symbolic-full-name", "HEAD"])?.stdout,
                b"refs/heads/feat\n",
                "{label}"
            );
            assert_eq!(git(native, &["rev-parse", "feat"])?.stdout, base, "{label}");
            git(native, &["fsck", "--strict"])?;
            if point == "stash.branch-before-apply" {
                assert!(
                    git(native, &["status", "--porcelain"])?.stdout.is_empty(),
                    "{label}"
                );
                rgit(native, &["stash", "pop", "--index"])?;
            } else {
                rgit(native, &["stash", "drop"])?;
            }
            assert_same(control, native, &label)?;
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_stash_branch_rechecks_live_and_final_unmap() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for (hash, backend) in MATRIX {
        for phase in ["live", "final-unmap"] {
            let label = format!("{hash}/{backend} {phase}");
            let Some(native) = fixture(hash, backend)? else {
                continue;
            };
            let root = native.path();
            let original = b"before\n";
            fs::write(root.join("mapped"), original)?;
            git(root, &["add", "mapped"])?;
            git(root, &["commit", "-qm", "mapped"])?;
            fs::write(root.join("mapped"), b"stashed\n")?;
            git(root, &["stash", "push", "-q"])?;
            let before = git(root, &["stash", "list"])?.stdout;
            // The mapped write dirties a path the entry records, possibly
            // without changing mtime or ctime; the command must refuse.
            let mut command = Command::new("python3");
            isolate(&mut command, root);
            let result = command
                .arg("-I")
                .arg(&helper)
                .arg(root)
                .arg(phase)
                .args([
                    "::command::",
                    env!("CARGO_BIN_EXE_rgit"),
                    "stash",
                    "branch",
                    "feat",
                ])
                .output()?;
            let report = String::from_utf8(result.stdout)?;
            assert!(result.status.success(), "{label}: {report}");
            if report.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                eprintln!("{report}");
                continue;
            }
            assert!(
                report.contains("STATUS PASS APFS") && report.contains("RESULT 128 "),
                "{label}: {report}"
            );
            let changed = original.iter().map(|byte| byte ^ 1).collect::<Vec<_>>();
            assert_eq!(fs::read(root.join("mapped"))?, changed, "{label}");
            assert_eq!(git(root, &["stash", "list"])?.stdout, before, "{label}");
            assert!(git(root, &["branch", "--list", "feat"])?.stdout.is_empty());
            assert_eq!(
                git(root, &["rev-parse", "--symbolic-full-name", "HEAD"])?.stdout,
                b"refs/heads/main\n"
            );
            git(root, &["checkout", "--", "mapped"])?;
            rgit(root, &["stash", "branch", "feat"])?;
            assert_eq!(fs::read(root.join("mapped"))?, b"stashed\n", "{label}");
            assert!(git(root, &["stash", "list"])?.stdout.is_empty());
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}
