//! Split-index (`link` + `sharedindex.<oid>`) and untracked-cache (`UNTR`)
//! differential, failpoint and native APFS oracles against black-box C Git.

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
    let home = root.join(".test-home");
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &home)
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
}

fn git_command(root: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(root);
    isolate(&mut command, root);
    command
}

fn git(root: &Path, args: &[&str]) -> Result<Output> {
    let output = git_command(root).args(args).output()?;
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn rgit_command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command.arg("-C").arg(root);
    isolate(&mut command, root);
    command
}

fn rgit_out(root: &Path, args: &[&str]) -> Result<Output> {
    Ok(rgit_command(root).args(args).output()?)
}

fn rgit(root: &Path, args: &[&str]) -> Result<Output> {
    let output = rgit_out(root, args)?;
    assert!(
        output.status.success(),
        "rgit {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn stdout(output: Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn fixture(hash: &str, backend: &str) -> Result<Option<tempfile::TempDir>> {
    let tmp = tempfile::tempdir()?;
    let out = git_command(tmp.path())
        .args([
            "init",
            "-q",
            "-b",
            "main",
            &format!("--object-format={hash}"),
            &format!("--ref-format={backend}"),
        ])
        .output()?;
    if !out.status.success() {
        if std::env::var_os("CI").is_none() && backend == "reftable" {
            eprintln!("SKIP C Git lacks reftable support for {hash}");
            return Ok(None);
        }
        return Err(format!("git init {hash}/{backend}: {out:?}").into());
    }
    fs::create_dir_all(tmp.path().join(".test-home"))?;
    fs::write(tmp.path().join(".git/info/exclude"), b".test-home/\n")?;
    Ok(Some(tmp))
}

fn seed(root: &Path, files: usize) -> Result {
    fs::create_dir_all(root.join("dir/sub"))?;
    for index in 0..files {
        fs::write(root.join(format!("f{index:03}")), format!("{index}\n"))?;
    }
    fs::write(root.join("dir/a"), b"a\n")?;
    fs::write(root.join("dir/sub/b"), b"b\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "seed"])?;
    Ok(())
}

fn hash_len(hash: &str) -> usize {
    if hash == "sha256" { 32 } else { 20 }
}

/// The payload of one index extension, located by walking from the end of
/// the entries is unnecessary: signatures are unique printable tags whose
/// size field must land exactly inside the extension area.
fn extension(index: &[u8], signature: &[u8; 4], hash: &str) -> Option<Vec<u8>> {
    let end = index.len().checked_sub(hash_len(hash))?;
    let mut found = None;
    for start in 12..end.saturating_sub(8) {
        if &index[start..start + 4] != signature {
            continue;
        }
        let size = u32::from_be_bytes(index[start + 4..start + 8].try_into().ok()?) as usize;
        if start + 8 + size <= end {
            found = Some(index[start + 8..start + 8 + size].to_vec());
        }
    }
    found
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn shared_base(root: &Path, hash: &str) -> Result<Option<String>> {
    let index = fs::read(root.join(".git/index"))?;
    Ok(extension(&index, b"link", hash).map(|link| hex(&link[..hash_len(hash)])))
}

fn shared_files(root: &Path) -> Result<Vec<String>> {
    let mut names: Vec<String> = fs::read_dir(root.join(".git"))?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("sharedindex."))
        .collect();
    names.sort();
    Ok(names)
}

fn same(root: &Path, args: &[&str]) -> Result {
    let expected = git_command(root).args(args).output()?;
    let actual = rgit_out(root, args)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?}: {actual:?} vs {expected:?}"
    );
    assert_eq!(
        stdout(actual),
        stdout(expected),
        "{args:?} differs from C Git"
    );
    Ok(())
}

fn compare_views(root: &Path) -> Result {
    for args in [
        &["ls-files", "-s"][..],
        &["status", "--porcelain"],
        &["diff", "--cached", "--name-status"],
        &["diff", "--name-status"],
        &["ls-files", "-o", "--exclude-standard"],
    ] {
        same(root, args)?;
    }
    let tree = stdout(git(root, &["write-tree"])?);
    assert_eq!(stdout(rgit(root, &["write-tree"])?), tree);
    Ok(())
}

#[test]
fn c_git_split_indexes_read_across_commands() -> Result {
    for (hash, backend) in MATRIX {
        for version in ["2", "4"] {
            let Some(tmp) = fixture(hash, backend)? else {
                continue;
            };
            let root = tmp.path();
            git(root, &["config", "index.version", version])?;
            seed(root, 30)?;
            git(root, &["update-index", "--split-index"])?;
            fs::write(root.join("f001"), b"changed\n")?;
            fs::write(root.join("dir/new"), b"new\n")?;
            git(root, &["rm", "-q", "--cached", "f002"])?;
            git(
                root,
                &[
                    "-c",
                    "splitIndex.maxPercentChange=100",
                    "add",
                    "f001",
                    "dir/new",
                ],
            )?;
            fs::write(root.join("f003"), b"unstaged\n")?;
            assert!(shared_base(root, hash)?.is_some(), "{hash}/{version}");
            compare_views(root)?;
            // Writers consume the combined view and keep the split mode.
            rgit(root, &["commit", "-qm", "split commit"])?;
            assert!(shared_base(root, hash)?.is_some(), "{hash}/{version}");
            same(root, &["status", "--porcelain"])?;
            assert_eq!(
                stdout(git(root, &["rev-parse", "HEAD^{tree}"])?),
                stdout(git(root, &["write-tree"])?)
            );
            rgit(root, &["checkout", "-b", "side"])?;
            rgit(root, &["reset", "--hard", "HEAD~1"])?;
            compare_views(root)?;
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn rgit_split_indexes_round_trip_with_c_git() -> Result {
    for (hash, backend) in MATRIX {
        let Some(tmp) = fixture(hash, backend)? else {
            continue;
        };
        let root = tmp.path();
        seed(root, 40)?;
        // Entries written in the index's own second are racily clean and get
        // restaged on every write; let the clock move past the seed files.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        rgit(root, &["update-index", "--split-index"])?;
        let base = shared_base(root, hash)?.ok_or("rgit wrote no link")?;
        assert_eq!(shared_files(root)?, [format!("sharedindex.{base}")]);
        // Git verifies the shared file's checksum and reads the same entries.
        compare_views(root)?;
        git(root, &["fsck", "--strict"])?;

        // Below the threshold rgit reuses the current base (git status above
        // may itself have rewritten it) and records only the replacement and
        // the addition in the main index.
        git(root, &["config", "splitIndex.maxPercentChange", "100"])?;
        let current = shared_base(root, hash)?.ok_or("git dropped the link")?;
        fs::write(root.join("f004"), b"edited\n")?;
        fs::write(root.join("added"), b"added\n")?;
        rgit(root, &["add", "f004", "added"])?;
        assert_eq!(shared_base(root, hash)?, Some(current));
        compare_views(root)?;
        // Index rewrites from a tree (rm, mv, restore) stay split.
        rgit(root, &["rm", "--cached", "f005"])?;
        assert!(shared_base(root, hash)?.is_some());
        compare_views(root)?;
        let staged = stdout(git(root, &["ls-files", "-s"])?);

        // C Git keeps working from rgit's split index, and vice versa.
        fs::write(root.join("f006"), b"git edit\n")?;
        git(root, &["add", "f006"])?;
        compare_views(root)?;
        rgit(root, &["commit", "-qm", "after split"])?;
        same(root, &["status", "--porcelain"])?;

        // A low threshold forces a fresh shared index on the next write.
        git(root, &["config", "splitIndex.maxPercentChange", "0"])?;
        let previous = shared_base(root, hash)?.ok_or("split mode lost")?;
        fs::write(root.join("f007"), b"again\n")?;
        rgit(root, &["add", "f007"])?;
        let fresh = shared_base(root, hash)?.ok_or("split mode lost")?;
        assert_ne!(fresh, previous);
        assert_ne!(fresh, base);
        compare_views(root)?;

        // --split-index pushes every entry into a new base; --no-split-index
        // writes a complete index that Git reads without a link.
        git(root, &["config", "--unset", "splitIndex.maxPercentChange"])?;
        rgit(root, &["update-index", "--no-split-index"])?;
        assert_eq!(shared_base(root, hash)?, None);
        compare_views(root)?;
        assert_ne!(stdout(git(root, &["ls-files", "-s"])?), staged);

        // core.splitIndex drives ordinary writers.
        git(root, &["config", "core.splitIndex", "true"])?;
        fs::write(root.join("f008"), b"configured\n")?;
        rgit(root, &["add", "f008"])?;
        assert!(shared_base(root, hash)?.is_some());
        compare_views(root)?;
        git(root, &["config", "core.splitIndex", "false"])?;
        fs::write(root.join("f009"), b"unsplit\n")?;
        rgit(root, &["add", "f009"])?;
        assert_eq!(shared_base(root, hash)?, None);
        compare_views(root)?;

        // Explicit requests against the configuration warn exactly like Git.
        let warned = rgit(root, &["update-index", "--split-index"])?;
        assert!(shared_base(root, hash)?.is_some());
        compare_views(root)?;
        let expected = git_command(root)
            .args(["update-index", "--split-index"])
            .output()?;
        assert_eq!(warned.stderr, expected.stderr);
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn missing_or_corrupt_shared_index_fails_closed() -> Result {
    for (hash, backend) in [("sha1", "files"), ("sha256", "files")] {
        let Some(tmp) = fixture(hash, backend)? else {
            continue;
        };
        let root = tmp.path();
        seed(root, 8)?;
        rgit(root, &["update-index", "--split-index"])?;
        let base = shared_base(root, hash)?.ok_or("no link")?;
        let shared = root.join(".git").join(format!("sharedindex.{base}"));
        let original = fs::read(&shared)?;
        let index = fs::read(root.join(".git/index"))?;
        fs::write(root.join("f001"), b"pending\n")?;

        let refuse = |label: &str| -> Result {
            for args in [
                &["status", "--porcelain"][..],
                &["ls-files", "-s"],
                &["diff", "--cached"],
                &["write-tree"],
                &["add", "f001"],
                &["commit", "-qam", "never"],
            ] {
                let out = rgit_out(root, args)?;
                assert_eq!(out.status.code(), Some(128), "{label} {args:?}: {out:?}");
            }
            assert_eq!(fs::read(root.join(".git/index"))?, index, "{label}");
            assert!(!root.join(".git/index.lock").exists(), "{label}");
            Ok(())
        };

        fs::remove_file(&shared)?;
        refuse("missing")?;
        let mut flipped = original.clone();
        flipped[20] ^= 1;
        fs::write(&shared, &flipped)?;
        refuse("corrupt")?;
        // A valid index under the wrong name is refused by its checksum.
        let mut other = original.clone();
        let entries_end = other.len() - hash_len(hash);
        other.truncate(entries_end);
        other.extend_from_slice(&vec![0x5a; hash_len(hash)]);
        fs::write(&shared, &other)?;
        refuse("checksum")?;
        #[cfg(unix)]
        {
            fs::remove_file(&shared)?;
            std::os::unix::fs::symlink(root.join("f001"), &shared)?;
            refuse("symlink")?;
        }
        fs::remove_file(&shared)?;
        fs::write(&shared, &original)?;
        same(root, &["ls-files", "-s"])?;
        rgit(root, &["add", "f001"])?;
        same(root, &["status", "--porcelain"])?;
    }
    Ok(())
}

#[test]
fn split_index_publication_failpoints_recover() -> Result {
    let stages = [
        "split-index.before-shared",
        "split-index.shared-published",
        "update-index.before-publish",
    ];
    for (hash, backend) in [("sha1", "files"), ("sha256", "reftable")] {
        for stage in stages {
            let Some(tmp) = fixture(hash, backend)? else {
                continue;
            };
            let root = tmp.path();
            seed(root, 12)?;
            git(root, &["update-index", "--split-index"])?;
            let before = fs::read(root.join(".git/index"))?;
            let listed = stdout(git(root, &["ls-files", "-s"])?);
            // A content change guarantees a new shared index to publish.
            fs::write(root.join("f001"), format!("{stage}\n"))?;
            let out = rgit_command(root)
                .args(["update-index", "--split-index", "f001"])
                .env("RGIT_FAILPOINT", stage)
                .output()?;
            assert!(!out.status.success(), "{stage}: {out:?}");

            // The published index never changes, and it never names a shared
            // index that is not durable: every referenced base verifies.
            assert_eq!(fs::read(root.join(".git/index"))?, before, "{stage}");
            assert_eq!(stdout(git(root, &["ls-files", "-s"])?), listed);
            assert!(stdout(git(root, &["status", "--porcelain"])?).contains(" M f001"));
            same(root, &["status", "--porcelain"])?;
            let locks: Vec<String> = fs::read_dir(root.join(".git"))?
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".lock"))
                .collect();
            match stage {
                "split-index.before-shared" => {
                    assert_eq!(locks.len(), 1, "{locks:?}");
                    assert!(locks[0].starts_with("sharedindex."), "{locks:?}");
                }
                "split-index.shared-published" => assert!(locks.is_empty(), "{locks:?}"),
                _ => {
                    assert_eq!(locks, ["index.lock"]);
                    let pending = fs::read(root.join(".git/index.lock"))?;
                    let link = extension(&pending, b"link", hash).ok_or("lock lacks link")?;
                    let name = format!("sharedindex.{}", hex(&link[..hash_len(hash)]));
                    let shared = fs::read(root.join(".git").join(&name))?;
                    assert_eq!(
                        &shared[shared.len() - hash_len(hash)..],
                        &link[..hash_len(hash)],
                        "the pending index names a complete, published base"
                    );
                }
            }
            // After the interrupted writer's own lock is removed (a manual
            // step), a retry completes and C Git agrees with the result.
            for lock in locks {
                fs::remove_file(root.join(".git").join(lock))?;
            }
            rgit(root, &["update-index", "--split-index", "f001"])?;
            assert!(shared_base(root, hash)?.is_some());
            assert_eq!(stdout(git(root, &["status", "--porcelain"])?), "M  f001\n");
            compare_views(root)?;
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

fn untracked_payload(root: &Path, hash: &str) -> Result<Option<Vec<u8>>> {
    Ok(extension(
        &fs::read(root.join(".git/index"))?,
        b"UNTR",
        hash,
    ))
}

#[test]
fn untracked_cache_matches_c_git_and_invalidates_changed_directories() -> Result {
    for (hash, backend) in MATRIX {
        let Some(tmp) = fixture(hash, backend)? else {
            continue;
        };
        let root = tmp.path();
        seed(root, 4)?;
        // A fresh cache is byte-identical to the one Git creates.
        git(root, &["update-index", "--untracked-cache"])?;
        let expected = untracked_payload(root, hash)?.ok_or("git wrote no UNTR")?;
        git(root, &["update-index", "--no-untracked-cache"])?;
        assert_eq!(untracked_payload(root, hash)?, None);
        rgit(root, &["update-index", "--untracked-cache"])?;
        assert_eq!(untracked_payload(root, hash)?, Some(expected.clone()));
        rgit(root, &["update-index", "--no-untracked-cache"])?;
        assert_eq!(untracked_payload(root, hash)?, None);
        rgit(root, &["update-index", "--force-untracked-cache"])?;
        assert_eq!(untracked_payload(root, hash)?, Some(expected));

        // Git fills the cache; rgit's index writes must invalidate every
        // directory whose tracked set changed so Git rescans it.
        fs::write(root.join("dir/untracked"), b"u\n")?;
        fs::write(root.join("dir/sub/later"), b"l\n")?;
        fs::create_dir_all(root.join("newdir/inner"))?;
        fs::write(root.join("newdir/inner/x"), b"x\n")?;
        fs::write(root.join("top"), b"t\n")?;
        git(root, &["status", "--porcelain"])?;
        let filled = untracked_payload(root, hash)?.ok_or("cache dropped")?;
        assert!(filled.len() > 100, "git status populated the cache");
        rgit(root, &["add", "dir/sub/later", "newdir/inner/x"])?;
        assert!(
            untracked_payload(root, hash)?.is_some(),
            "rgit kept the cache"
        );
        let status = stdout(git(root, &["status", "--porcelain"])?);
        assert_eq!(
            status, "A  dir/sub/later\nA  newdir/inner/x\n?? dir/untracked\n?? top\n",
            "{hash}/{backend}"
        );
        same(root, &["status", "--porcelain"])?;
        rgit(root, &["rm", "--cached", "dir/a"])?;
        let status = stdout(git(root, &["status", "--porcelain"])?);
        assert!(status.contains("?? dir/a\n"), "{status}");
        same(root, &["status", "--porcelain"])?;
        rgit(root, &["commit", "-qm", "tracked"])?;
        same(root, &["status", "--porcelain"])?;

        // core.untrackedCache drives ordinary writers.
        git(root, &["config", "core.untrackedCache", "false"])?;
        fs::write(root.join("f000"), b"drop\n")?;
        rgit(root, &["add", "f000"])?;
        assert_eq!(untracked_payload(root, hash)?, None);
        git(root, &["config", "core.untrackedCache", "true"])?;
        fs::write(root.join("f001"), b"create\n")?;
        rgit(root, &["add", "f001"])?;
        assert!(untracked_payload(root, hash)?.is_some());
        same(root, &["status", "--porcelain"])?;
        git(root, &["config", "core.untrackedCache", "keep"])?;
        rgit(root, &["update-index", "--split-index"])?;
        assert!(untracked_payload(root, hash)?.is_some());
        assert!(shared_base(root, hash)?.is_some());
        same(root, &["status", "--porcelain"])?;
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn test_untracked_cache_reports_like_c_git() -> Result {
    let Some(tmp) = fixture("sha1", "files")? else {
        return Ok(());
    };
    let root = tmp.path();
    seed(root, 2)?;
    let before = fs::read(root.join(".git/index"))?;
    let expected = git_command(root)
        .args(["update-index", "--test-untracked-cache"])
        .output()?;
    let actual = rgit_out(root, &["update-index", "--test-untracked-cache"])?;
    assert_eq!(actual.status.code(), expected.status.code());
    assert_eq!(
        String::from_utf8_lossy(&actual.stderr),
        String::from_utf8_lossy(&expected.stderr)
    );
    assert_eq!(fs::read(root.join(".git/index"))?, before);
    assert_eq!(stdout(git(root, &["status", "--porcelain"])?), "");
    // The last of the four cache options wins, as in Git.
    rgit(
        root,
        &[
            "update-index",
            "--test-untracked-cache",
            "--untracked-cache",
        ],
    )?;
    assert!(untracked_payload(root, "sha1")?.is_some());
    rgit(
        root,
        &["update-index", "--untracked-cache", "--no-untracked-cache"],
    )?;
    assert_eq!(untracked_payload(root, "sha1")?, None);
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_live_and_final_unmap_split_index_add() -> Result {
    let helper: std::path::PathBuf =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for (hash, backend) in MATRIX {
        for phase in ["live", "final-unmap"] {
            let Some(tmp) = fixture(hash, backend)? else {
                continue;
            };
            let root = tmp.path();
            seed(root, 6)?;
            let original = b"mapped before\n";
            fs::write(root.join("mapped"), original)?;
            git(root, &["add", "mapped"])?;
            git(root, &["commit", "-qm", "mapped"])?;
            git(root, &["config", "core.splitIndex", "true"])?;
            git(root, &["config", "core.untrackedCache", "true"])?;
            git(root, &["update-index", "--split-index"])?;
            git(root, &["status", "--porcelain"])?;
            let mut command = Command::new("python3");
            command
                .current_dir(root)
                .arg("-I")
                .arg(&helper)
                .arg(root)
                .arg(phase)
                .args(["::command::", env!("CARGO_BIN_EXE_rgit"), "add", "mapped"]);
            isolate(&mut command, root);
            let result = command.output()?;
            let report = String::from_utf8(result.stdout)?;
            assert!(result.status.success(), "{report}");
            if report.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                eprintln!("{report}");
                continue;
            }
            assert!(
                report.contains("STATUS PASS APFS") && report.contains("RESULT 0 "),
                "{report}"
            );
            let changed: Vec<u8> = original.iter().map(|byte| byte ^ 1).collect();
            assert_eq!(git(root, &["show", ":mapped"])?.stdout, changed);
            let base = shared_base(root, hash)?.ok_or("split mode lost")?;
            assert!(root.join(format!(".git/sharedindex.{base}")).is_file());
            assert!(untracked_payload(root, hash)?.is_some());
            compare_views(root)?;
            git(root, &["fsck", "--strict"])?;
            eprintln!("PASS native APFS split index add {hash}/{backend} {phase}");
        }
    }
    Ok(())
}
