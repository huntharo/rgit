//! PWR-600 plumbing parity and publication boundaries.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::support::{Result, git, git_command};

const HASHES: [&str; 2] = ["sha1", "sha256"];
const BACKENDS: [&str; 2] = ["files", "reftable"];

fn initialize(root: &Path, hash: &str, backend: &str) -> Result<bool> {
    let result = git_command(root)
        .args([
            "init",
            "-q",
            "-b",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            backend,
        ])
        .output()?;
    if !result.status.success()
        && backend == "reftable"
        && std::env::var_os("CI").is_none()
        && String::from_utf8_lossy(&result.stderr).contains("unknown option")
    {
        eprintln!("SKIP {hash}/{backend}: C Git lacks reftable support");
        return Ok(false);
    }
    success(result)?;
    git(root, &["config", "core.autocrlf", "false"])?;
    git(root, &["config", "commit.gpgsign", "false"])?;
    Ok(true)
}

pub(super) fn native(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
    command
}

fn success(output: Output) -> Result<Output> {
    assert!(output.status.success(), "{output:?}");
    Ok(output)
}

pub(super) fn stream_subprocess(
    mut command: Command,
    args: &[&str],
    input: &[u8],
) -> Result<Output> {
    let mut child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut writer = child.stdin.take().ok_or("missing input pipe")?;
    std::thread::scope(|scope| {
        let send = scope.spawn(move || writer.write_all(input));
        let output = child.wait_with_output()?;
        let write = send.join().map_err(|_| "stdin writer panicked")?;
        if output.status.success() {
            write?;
        }
        Ok(output)
    })
}

pub(super) fn stream(mut command: Command, args: &[&str], input: &[u8]) -> Result<Output> {
    command.args(args);
    crate::support::run_rgit_or_spawn(&mut command, input)
}

pub(super) fn remove_fixture_file(path: &Path) -> Result {
    #[cfg(windows)]
    {
        let mut permissions = path.metadata()?.permissions();
        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "Windows read-only attribute"
        )]
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions)?;
    }
    fs::remove_file(path)?;
    Ok(())
}

fn commit(root: &Path, message: &str) -> Result<String> {
    git(root, &["commit", "-qm", message, "--allow-empty"])?;
    Ok(
        String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
            .trim()
            .to_owned(),
    )
}

fn checkout_fixture(root: &Path) -> Result {
    fs::create_dir(root.join("dir"))?;
    fs::write(root.join("dir/file name"), b"indexed\n")?;
    fs::write(root.join(".gitattributes"), b"dir/** text eol=crlf\n")?;
    git(root, &["add", "."])?;
    Ok(())
}

// upstream=t2005
#[test]
fn checkout_index_converts_refreshes_and_selects_paths() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            if !initialize(root, hash, backend)? {
                continue;
            }
            checkout_fixture(root)?;
            commit(root, "fixture")?;
            let file = root.join("dir/file name");
            fs::write(&file, b"changed\n")?;
            for args in [
                &["checkout-index", "-q", "--", "dir/file name"][..],
                &["checkout-index", "--", "absent"],
            ] {
                let actual = native(root).args(args).output()?;
                let expected = git_command(root).args(args).output()?;
                assert_eq!(actual.status, expected.status, "{actual:?}");
                assert_eq!(actual.stderr, expected.stderr);
            }
            fs::remove_file(&file)?;
            success(native(root).args(["checkout-index", "-an"]).output()?)?;
            assert!(!file.exists());
            git(root, &["checkout-index", "--prefix=git-export/", "-a"])?;
            success(
                native(root)
                    .args(["checkout-index", "--prefix=./rgit-export/", "-az"])
                    .output()?,
            )?;
            assert_eq!(
                fs::read(root.join("git-export/dir/file name"))?,
                b"indexed\r\n"
            );
            assert_eq!(
                fs::read(root.join("rgit-export/dir/file name"))?,
                b"indexed\r\n"
            );
            success(stream(
                native(root),
                &["checkout-index", "--stdin", "-zu"],
                b"dir/file name\0",
            )?)?;
            assert_eq!(fs::read(&file)?, b"indexed\r\n");
            assert!(
                git(root, &["diff-files", "--name-only", "--", "dir/file name"])?
                    .stdout
                    .is_empty()
            );
            assert!(
                String::from_utf8(git(root, &["ls-files", "--debug", "dir/file name"])?.stdout)?
                    .contains("size: 9")
            );
            fs::remove_file(&file)?;
            success(stream(
                native(root),
                &["checkout-index", "--stdin"],
                b"\"dir/file name\"\n",
            )?)?;
            assert_eq!(fs::read(&file)?, b"indexed\r\n");
            fs::remove_file(&file)?;
            success(
                native(root)
                    .current_dir(root.join("dir"))
                    .args(["checkout-index", "--", "file name"])
                    .output()?,
            )?;
            assert_eq!(fs::read(&file)?, b"indexed\r\n");
            fs::remove_file(&file)?;
            git(root, &["update-index", "--skip-worktree", "dir/file name"])?;
            success(native(root).args(["checkout-index", "-a"]).output()?)?;
            assert!(!file.exists());
        }
    }
    Ok(())
}

fn stage_fixture(root: &Path) -> Result {
    let mut edits = String::new();
    for (stage, data) in [(2, b"ours\n".as_slice()), (3, b"theirs\n")] {
        let oid = success(stream(
            git_command(root),
            &["hash-object", "-w", "--stdin"],
            data,
        )?)?;
        edits.push_str(&format!(
            "100644 {} {stage}\tfile name\n",
            String::from_utf8(oid.stdout)?.trim()
        ));
    }
    success(stream(
        git_command(root),
        &["update-index", "--index-info"],
        edits.as_bytes(),
    )?)?;
    Ok(())
}

fn staged_payloads(root: &Path, output: Output) -> Result<Vec<Option<Vec<u8>>>> {
    let stdout = success(output)?.stdout;
    let record = String::from_utf8(stdout)?;
    let (names, path) = record.split_once('\t').ok_or("missing checkout record")?;
    assert_eq!(path, "file name\0");
    names
        .split(' ')
        .map(|name| {
            if name == "." {
                return Ok(None);
            }
            let data = fs::read(root.join(name))?;
            fs::remove_file(root.join(name))?;
            Ok(Some(data))
        })
        .collect()
}

// upstream=t2005
#[test]
fn checkout_index_temporary_and_conflict_stages_match_git() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            if !initialize(root, hash, backend)? {
                continue;
            }
            stage_fixture(root)?;
            let index = fs::read(root.join(".git/index"))?;
            for args in [
                [
                    "checkout-index",
                    "-z",
                    "--stage=all",
                    "-u",
                    "--",
                    "file name",
                ],
                [
                    "checkout-index",
                    "-z",
                    "--stage=2",
                    "--temp",
                    "--",
                    "file name",
                ],
            ] {
                assert_eq!(
                    staged_payloads(root, native(root).args(args).output()?)?,
                    staged_payloads(root, git_command(root).args(args).output()?)?
                );
            }
            assert_eq!(fs::read(root.join(".git/index"))?, index);
            assert!(!root.join("file name").exists());
            success(
                native(root)
                    .args(["checkout-index", "--stage=3", "--", "file name"])
                    .output()?,
            )?;
            assert_eq!(fs::read(root.join("file name"))?, b"theirs\n");
        }
    }
    Ok(())
}

// upstream=t2005
#[cfg(unix)]
#[test]
fn checkout_index_refuses_leading_symlinks_before_any_publication() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            if !initialize(root, hash, backend)? {
                continue;
            }
            checkout_fixture(root)?;
            fs::rename(root.join("dir"), root.join("elsewhere"))?;
            fs::write(root.join("elsewhere/file name"), b"precious\n")?;
            std::os::unix::fs::symlink("elsewhere", root.join("dir"))?;
            fs::remove_file(root.join(".gitattributes"))?;
            let index = fs::read(root.join(".git/index"))?;
            let out = native(root).args(["checkout-index", "-afu"]).output()?;
            assert!(!out.status.success(), "{out:?}");
            assert!(!root.join(".gitattributes").exists());
            assert_eq!(fs::read(root.join(".git/index"))?, index);
            assert_eq!(fs::read(root.join("elsewhere/file name"))?, b"precious\n");
            assert!(root.join("dir").is_symlink());
            let out = native(root)
                .args(["checkout-index", "-af", "--prefix=dir/"])
                .output()?;
            assert!(!out.status.success(), "{out:?}");
            assert!(!root.join("elsewhere/.gitattributes").exists());
        }
    }
    Ok(())
}

fn references(root: &Path) -> Result<Vec<u8>> {
    Ok(git(
        root,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname) %(symref)",
        ],
    )?
    .stdout)
}

// upstream=t0602
// upstream=t0614
// upstream=t1465
#[test]
fn ref_transactions_match_git_and_reject_stale_or_overlapping_edits() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let left = tempfile::tempdir()?;
            let right = tempfile::tempdir()?;
            if !initialize(left.path(), hash, backend)? || !initialize(right.path(), hash, backend)?
            {
                continue;
            }
            let base = commit(left.path(), "base")?;
            assert_eq!(base, commit(right.path(), "base")?);
            let tip = commit(left.path(), "tip")?;
            assert_eq!(tip, commit(right.path(), "tip")?);
            for (nul, input) in [
                (
                    false,
                    format!(
                        "start\ncreate refs/heads/other {base}\nsymref-create refs/heads/alias refs/heads/other\nprepare\ncommit\n"
                    ),
                ),
                (
                    true,
                    format!(
                        "start\0update refs/heads/other\0{tip}\0{base}\0option no-deref\0symref-update refs/heads/alias\0refs/heads/main\0ref\0refs/heads/other\0prepare\0commit\0"
                    ),
                ),
                (
                    false,
                    format!(
                        "option no-deref\nsymref-verify refs/heads/alias refs/heads/main\nverify refs/heads/other {tip}\n"
                    ),
                ),
                (
                    false,
                    format!("start\nupdate refs/heads/other {base}\nprepare\nabort\n"),
                ),
                (
                    true,
                    "option no-deref\0symref-delete refs/heads/alias\0refs/heads/main\0".to_owned(),
                ),
                (
                    false,
                    format!("create refs/heads/fail {tip}\nupdate refs/heads/other {tip} {base}\n"),
                ),
                (
                    false,
                    format!("delete refs/heads/other\ncreate refs/heads/other/child {tip}\n"),
                ),
                (
                    false,
                    format!(
                        "create refs/heads/parent {tip}\ncreate refs/heads/parent/child {tip}\n"
                    ),
                ),
            ] {
                let mut lhs = vec!["refs", "update", "--stdin"];
                let mut rhs = vec!["update-ref", "--stdin"];
                if nul {
                    lhs.push("-z");
                    rhs.push("-z");
                }
                let actual = stream(native(left.path()), &lhs, input.as_bytes())?;
                let expected = stream(git_command(right.path()), &rhs, input.as_bytes())?;
                assert_eq!(
                    actual.status, expected.status,
                    "{input:?}: {actual:?}, {expected:?}"
                );
                assert_eq!(actual.stdout, expected.stdout, "{input:?}: {actual:?}");
                assert_eq!(
                    references(left.path())?,
                    references(right.path())?,
                    "{input:?}"
                );
            }
            for (root, mut driver) in [
                (left.path(), native(left.path())),
                (right.path(), git_command(right.path())),
            ] {
                git(
                    root,
                    &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
                )?;
                success(
                    driver
                        .args(["update-ref", "--no-deref", "refs/heads/alias", &base])
                        .output()?,
                )?;
            }
            assert_eq!(references(left.path())?, references(right.path())?);
            git(
                left.path(),
                &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
            )?;
            success(
                native(left.path())
                    .args(["update-ref", "--no-deref", "-d", "refs/heads/alias"])
                    .output()?,
            )?;
            assert_eq!(
                git(left.path(), &["rev-parse", "main"])?.stdout,
                format!("{tip}\n").as_bytes()
            );
            for (root, mut driver) in [
                (left.path(), native(left.path())),
                (right.path(), git_command(right.path())),
            ] {
                success(
                    driver
                        .args(["update-ref", "--no-deref", "HEAD", &base])
                        .output()?,
                )?;
                assert_eq!(
                    git(root, &["rev-parse", "HEAD"])?.stdout,
                    format!("{base}\n").as_bytes()
                );
                assert_eq!(
                    git(root, &["rev-parse", "main"])?.stdout,
                    format!("{tip}\n").as_bytes()
                );
                assert!(
                    !git_command(root)
                        .args(["symbolic-ref", "-q", "HEAD"])
                        .output()?
                        .status
                        .success()
                );
            }
            success(
                native(left.path())
                    .args(["refs", "verify", "--strict"])
                    .output()?,
            )?;
        }
    }
    Ok(())
}

pub(super) fn listed_table(root: &Path) -> Result<PathBuf> {
    let dir = root.join(".git/reftable");
    let list = fs::read_to_string(dir.join("tables.list"))?;
    Ok(dir.join(list.lines().last().ok_or("missing reftable")?))
}

// upstream=t0602
// upstream=t0614
#[test]
fn refs_verify_reports_corrupt_loose_packed_and_table_bytes() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            if !initialize(root, hash, backend)? {
                continue;
            }
            commit(root, "before verify")?;
            let args = ["refs", "verify"];
            success(native(root).args(args).output()?)?;
            if backend == "files" {
                for (name, bytes, diagnostic) in [
                    (".git/refs/heads/bad", b"oops\n".as_slice(), "badRefContent"),
                    (".git/refs/heads/bad", b"ref: bad\n", "badReferentName"),
                    (".git/ORIG_HEAD", b"invalid\n", "badRefContent"),
                    (".git/packed-refs", b"oops\n", "badPackedRefEntry"),
                ] {
                    let path = root.join(name);
                    fs::write(&path, bytes)?;
                    let actual = native(root).args(args).output()?;
                    let expected = git_command(root).args(args).output()?;
                    assert_eq!(actual.status.code(), Some(255), "{actual:?}");
                    assert_eq!(actual.status, expected.status);
                    assert!(String::from_utf8(actual.stderr)?.contains(diagnostic));
                    assert!(String::from_utf8(expected.stderr)?.contains(diagnostic));
                    fs::remove_file(path)?;
                }
            } else {
                let path = listed_table(root)?;
                let before = fs::read(&path)?;
                let mut broken = before.clone();
                broken[0] ^= 1;
                // Reftable files can be read-only. Replace the private fixture
                // name with a separately written corrupt table.
                let corrupt = path.with_extension("corrupt");
                fs::write(&corrupt, &broken)?;
                remove_fixture_file(&path)?;
                fs::rename(corrupt, &path)?;
                let actual = native(root).args(args).output()?;
                assert_eq!(actual.status.code(), Some(255), "{actual:?}");
                assert!(String::from_utf8(actual.stderr)?.contains("reference database"));
                fs::write(path, before)?;
            }
            success(native(root).args(args).output()?)?;
            if backend == "files" {
                let path = root.join(".git/packed-refs");
                let oid = "1".repeat(if hash == "sha1" { 40 } else { 64 });
                fs::write(
                    path,
                    format!("# pack-refs with: sorted\n{oid} refs/heads/z\n{oid} refs/heads/a\n"),
                )?;
                let actual = native(root).args(args).output()?;
                let expected = git_command(root).args(args).output()?;
                assert_eq!(actual.status, expected.status, "{actual:?}");
                assert_eq!(actual.stderr, expected.stderr);
            }
        }
    }
    Ok(())
}

fn pack_dir(root: &Path) -> PathBuf {
    root.join(".git/objects/pack")
}

pub(super) fn make_pack(
    root: &Path,
    name: &str,
    count: usize,
) -> Result<(PathBuf, BTreeSet<String>)> {
    let mut ids = BTreeSet::new();
    for index in 0..count {
        let content = format!("{name} object {index}\n");
        let out = success(stream(
            git_command(root),
            &["hash-object", "-w", "--stdin"],
            content.as_bytes(),
        )?)?;
        ids.insert(String::from_utf8(out.stdout)?.trim().to_owned());
    }
    let input = ids.iter().cloned().collect::<Vec<_>>().join("\n") + "\n";
    let basename = pack_dir(root).join("pack");
    let out = success(stream(
        git_command(root),
        &[
            "pack-objects",
            basename.to_str().ok_or("invalid pack directory")?,
        ],
        input.as_bytes(),
    )?)?;
    let checksum = String::from_utf8(out.stdout)?.trim().to_owned();
    for id in &ids {
        remove_fixture_file(&root.join(".git/objects").join(&id[..2]).join(&id[2..]))?;
    }
    Ok((pack_dir(root).join(format!("pack-{checksum}.idx")), ids))
}

fn pack_objects(root: &Path) -> Result<BTreeMap<PathBuf, BTreeSet<String>>> {
    let mut packs = BTreeMap::new();
    for entry in fs::read_dir(pack_dir(root))? {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "idx") {
            continue;
        }
        let output = git(
            root,
            &[
                "verify-pack",
                "-v",
                path.to_str().ok_or("invalid pack path")?,
            ],
        )?;
        let ids = String::from_utf8(output.stdout)?
            .lines()
            .filter_map(|line| {
                let (candidate, _) = line.split_once(' ')?;
                (matches!(candidate.len(), 40 | 64)
                    && candidate.bytes().all(|b| b.is_ascii_hexdigit()))
                .then(|| candidate.to_owned())
            })
            .collect();
        packs.insert(path, ids);
    }
    Ok(packs)
}

// upstream=t7705
#[test]
fn geometric_repack_rolls_up_small_packs_and_keeps_large_and_marked_packs() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            for c_git in [true, false] {
                let temp = tempfile::tempdir()?;
                let root = temp.path();
                if !initialize(root, hash, backend)? {
                    continue;
                }
                let (first, mut rolled) = make_pack(root, "first", 2)?;
                let (second, ids) = make_pack(root, "second", 3)?;
                rolled.extend(ids);
                let (large, large_ids) = make_pack(root, "large", 20)?;
                let (keep, keep_ids) = make_pack(root, "keep", 2)?;
                fs::write(keep.with_extension("keep"), b"fixture\n")?;
                let large_pack = fs::read(large.with_extension("pack"))?;
                let mut command = if c_git {
                    git_command(root)
                } else {
                    native(root)
                };
                success(
                    command
                        .args(["repack", "--geometric=2", "-dl", "--write-midx", "-b"])
                        .output()?,
                )?;
                let packs = pack_objects(root)?;
                assert_eq!(packs.len(), 3, "{packs:?}");
                assert_eq!(packs.get(&large), Some(&large_ids));
                assert_eq!(packs.get(&keep), Some(&keep_ids));
                assert!(!first.exists() && !second.exists());
                assert!(packs.values().any(|ids| *ids == rolled), "{packs:?}");
                assert_eq!(fs::read(large.with_extension("pack"))?, large_pack);
                git(root, &["multi-pack-index", "verify"])?;
            }
        }
    }
    Ok(())
}

// upstream=t7705
#[test]
fn geometric_repack_leaves_an_existing_progression_alone() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            if !initialize(root, hash, backend)? {
                continue;
            }
            for (label, count) in [("small", 1), ("medium", 2), ("large", 4)] {
                make_pack(root, label, count)?;
            }
            let before = pack_objects(root)?;
            let donor = tempfile::tempdir()?;
            initialize(donor.path(), hash, "files")?;
            let duplicate = success(stream(
                git_command(donor.path()),
                &["hash-object", "-w", "--stdin"],
                b"small object 0\n",
            )?)?;
            let duplicate = String::from_utf8(duplicate.stdout)?;
            let duplicate = duplicate.trim();
            let relative = Path::new(".git/objects")
                .join(&duplicate[..2])
                .join(&duplicate[2..]);
            let path = root.join(&relative);
            fs::create_dir_all(path.parent().ok_or("missing loose fanout")?)?;
            fs::copy(donor.path().join(relative), &path)?;
            assert!(path.exists());
            success(
                native(root)
                    .args(["repack", "--geometric=2", "-dl"])
                    .output()?,
            )?;
            assert_eq!(pack_objects(root)?, before);
            assert!(!path.exists());
        }
    }
    Ok(())
}

// upstream=t7705
#[test]
fn geometric_repack_rejects_invalid_options_and_writes_a_midx_bitmap() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            if !initialize(root, hash, backend)? {
                continue;
            }
            checkout_fixture(root)?;
            commit(root, "reachable")?;
            for args in [
                ["repack", "--geometric=1", "-d"],
                ["repack", "--geometric=x", "-d"],
                ["repack", "--geometric=2", "-a"],
                ["repack", "--geometric=2", "-A"],
                ["repack", "--geometric=2", "-b"],
            ] {
                assert!(
                    !native(root).args(args).output()?.status.success(),
                    "{args:?}"
                );
                assert_eq!(fs::read_dir(pack_dir(root))?.count(), 0);
            }
            success(
                native(root)
                    .args(["repack", "--geometric=2", "-d", "--write-midx", "-b"])
                    .output()?,
            )?;
            git(root, &["multi-pack-index", "verify"])?;
            git(root, &["fsck", "--strict", "--no-dangling"])?;
            assert!(
                fs::read_dir(pack_dir(root))?.any(|entry| entry.is_ok_and(|entry| {
                    let name = entry.file_name();
                    name.to_str().is_some_and(|name| {
                        name.starts_with("multi-pack-index-") && name.ends_with(".bitmap")
                    })
                }))
            );
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn checkout_index_recovers_before_and_after_worktree_publication() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            for (point, published) in [
                ("checkout-index.prepared", false),
                ("checkout-index.before-worktree", false),
                ("checkout-index.worktree-published", true),
                ("checkout-index.before-index", true),
            ] {
                let temp = tempfile::tempdir()?;
                let root = temp.path();
                if !initialize(root, hash, backend)? {
                    continue;
                }
                checkout_fixture(root)?;
                let file = root.join("dir/file name");
                fs::write(&file, b"original\r\n")?;
                let index = fs::read(root.join(".git/index"))?;
                let args = ["checkout-index", "-fu", "--", "dir/file name"];
                let out = native(root)
                    .env("RGIT_FAILPOINT", format!("{point}:error"))
                    .args(args)
                    .output()?;
                assert_eq!(out.status.code(), Some(128), "{point}: {out:?}");
                assert!(String::from_utf8(out.stderr)?.contains(point));
                assert_eq!(fs::read(root.join(".git/index"))?, index, "{point}");
                let expected = if published {
                    b"indexed\r\n".as_slice()
                } else {
                    b"original\r\n"
                };
                assert_eq!(fs::read(&file)?, expected);
                assert!(!root.join(".git/index.lock").exists());
                success(native(root).args(args).output()?)?;
                assert_eq!(fs::read(file)?, b"indexed\r\n");
                assert!(
                    git(root, &["diff-files", "--", "dir/file name"])?
                        .stdout
                        .is_empty()
                );
            }
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn ref_transaction_interruption_leaves_old_refs_and_preserves_foreign_locks() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            if !initialize(root, hash, backend)? {
                continue;
            }
            let tip = commit(root, "existing")?;
            let before = references(root)?;
            let input = format!(
                "create refs/heads/new {tip}\nsymref-create refs/heads/alias refs/heads/main\n"
            );
            let args = ["refs", "update", "--stdin"];
            for point in if backend == "files" {
                &["update-ref.prepared"][..]
            } else {
                &["update-ref.prepared", "reftable.table-written"][..]
            } {
                let mut command = native(root);
                command.env("RGIT_FAILPOINT", format!("{point}:error"));
                let out = stream(command, &args, input.as_bytes())?;
                assert_eq!(out.status.code(), Some(128), "{point}: {out:?}");
                assert!(String::from_utf8(out.stderr)?.contains(point));
                assert_eq!(references(root)?, before);
                git(root, &["fsck", "--strict", "--no-dangling"])?;
            }
            let lock = root.join(if backend == "files" {
                ".git/refs/heads/new.lock"
            } else {
                ".git/reftable/tables.list.lock"
            });
            fs::write(&lock, b"owned elsewhere")?;
            let out = stream(native(root), &args, input.as_bytes())?;
            assert!(!out.status.success(), "{out:?}");
            assert_eq!(fs::read(&lock)?, b"owned elsewhere");
            assert_eq!(references(root)?, before);
            fs::remove_file(lock)?;
            success(stream(native(root), &args, input.as_bytes())?)?;
            assert_eq!(
                git(root, &["rev-parse", "new"])?.stdout,
                format!("{tip}\n").as_bytes()
            );
            assert_eq!(
                git(root, &["symbolic-ref", "refs/heads/alias"])?.stdout,
                b"refs/heads/main\n"
            );
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn geometric_repack_interruption_keeps_all_objects_readable() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            for point in [
                "maintenance.pack-before-index",
                "maintenance.before-midx",
                "maintenance.before-prune",
                "maintenance.old-index-removed",
            ] {
                let temp = tempfile::tempdir()?;
                let root = temp.path();
                if !initialize(root, hash, backend)? {
                    continue;
                }
                let (_, mut ids) = make_pack(root, "first", 2)?;
                ids.extend(make_pack(root, "second", 3)?.1);
                let args = ["repack", "--geometric=2", "-d", "--write-midx"];
                let out = native(root)
                    .env("RGIT_FAILPOINT", format!("{point}:error"))
                    .args(args)
                    .output()?;
                assert_eq!(out.status.code(), Some(128), "{point}: {out:?}");
                assert!(String::from_utf8(out.stderr)?.contains(point));
                for id in ids {
                    assert_eq!(git(root, &["cat-file", "-t", &id])?.stdout, b"blob\n");
                }
                success(native(root).args(args).output()?)?;
                git(root, &["multi-pack-index", "verify"])?;
                git(root, &["fsck", "--strict", "--no-dangling"])?;
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn mmap_gate(root: &Path, phase: &str, expected: &[i32], args: &[&[&str]]) -> Result<bool> {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    let mut command = Command::new("python3");
    command
        .arg(helper)
        .arg(root)
        .arg(phase)
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
    for args in args {
        command
            .args(["::command::", env!("CARGO_BIN_EXE_rgit")])
            .args(*args);
    }
    let output = success(command.output()?)?;
    let log = String::from_utf8(output.stdout)?;
    if log.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
        eprintln!("{log}");
        return Ok(false);
    }
    assert!(log.contains("STATUS PASS APFS"), "{log}");
    assert_eq!(
        log.lines()
            .filter_map(|line| line.strip_prefix("RESULT "))
            .map(|line| line
                .split_once(' ')
                .map_or(line, |(status, _)| status)
                .parse::<i32>())
            .collect::<std::result::Result<Vec<_>, _>>()?,
        expected,
        "{log}"
    );
    Ok(true)
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_live_and_final_unmap_gates() -> Result {
    native_apfs_checkout_index_handles_live_and_final_unmapped_edits()?;
    native_apfs_refs_detect_live_and_final_unmapped_corruption()?;
    native_apfs_geometric_repack_refuses_live_and_final_unmapped_pack_changes()
}

#[cfg(target_os = "macos")]
fn native_apfs_checkout_index_handles_live_and_final_unmapped_edits() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            for phase in ["live", "final-unmap"] {
                let temp = tempfile::tempdir()?;
                let root = temp.path();
                if !initialize(root, hash, backend)? {
                    continue;
                }
                let original = vec![b'A'; 8192];
                fs::write(root.join("mapped"), &original)?;
                git(root, &["add", "mapped"])?;
                if mmap_gate(root, phase, &[1], &[&["checkout-index", "-u", "mapped"]])? {
                    assert_eq!(fs::read(root.join("mapped"))?, vec![b'@'; original.len()]);
                }
                fs::write(root.join("mapped"), &original)?;
                let old = root.join("mapped-old");
                fs::hard_link(root.join("mapped"), &old)?;
                if mmap_gate(root, phase, &[0], &[&["checkout-index", "-fu", "mapped"]])? {
                    assert_eq!(fs::read(root.join("mapped"))?, original);
                    assert_eq!(fs::read(old)?, vec![b'@'; original.len()]);
                    assert!(
                        git(root, &["diff-files", "--", "mapped"])?
                            .stdout
                            .is_empty()
                    );
                }
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn native_apfs_refs_detect_live_and_final_unmapped_corruption() -> Result {
    use std::os::unix::fs::PermissionsExt;

    for hash in HASHES {
        for backend in BACKENDS {
            for phase in ["live", "final-unmap"] {
                let temp = tempfile::tempdir()?;
                let root = temp.path();
                if !initialize(root, hash, backend)? {
                    continue;
                }
                let tip = commit(root, "existing")?;
                let source = if backend == "files" {
                    git(
                        root,
                        &["symbolic-ref", "refs/heads/source", "refs/heads/main"],
                    )?;
                    root.join(".git/refs/heads/source")
                } else {
                    git(root, &["update-ref", "refs/heads/source", &tip])?;
                    listed_table(root)?
                };
                let before = fs::read(&source)?;
                fs::set_permissions(&source, fs::Permissions::from_mode(0o644))?;
                fs::hard_link(&source, root.join("mapped"))?;
                let args = [
                    &["refs", "verify"][..],
                    &["refs", "update", "refs/heads/source", &tip, &tip],
                ];
                if mmap_gate(root, phase, &[255, 128], &args)? {
                    assert_eq!(
                        fs::read(&source)?,
                        before.iter().map(|byte| byte ^ 1).collect::<Vec<_>>()
                    );
                    fs::write(&source, before)?;
                    git(root, &["fsck", "--strict", "--no-dangling"])?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn native_apfs_geometric_repack_refuses_live_and_final_unmapped_pack_changes() -> Result {
    use std::os::unix::fs::PermissionsExt;

    for hash in HASHES {
        for backend in BACKENDS {
            for phase in ["live", "final-unmap"] {
                let temp = tempfile::tempdir()?;
                let root = temp.path();
                if !initialize(root, hash, backend)? {
                    continue;
                }
                let (index, _) = make_pack(root, "first", 2)?;
                make_pack(root, "second", 3)?;
                let path = index.with_extension("pack");
                let before = fs::read(&path)?;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
                fs::hard_link(&path, root.join("mapped"))?;
                let args = ["repack", "--geometric=2", "-d", "--write-midx"];
                if mmap_gate(root, phase, &[128], &[&args])? {
                    assert!(index.exists());
                    assert!(!pack_dir(root).join("multi-pack-index").exists());
                    assert_eq!(
                        fs::read(&path)?,
                        before.iter().map(|byte| byte ^ 1).collect::<Vec<_>>()
                    );
                    fs::write(path, before)?;
                    success(native(root).args(args).output()?)?;
                    git(root, &["multi-pack-index", "verify"])?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[test]
fn native_apfs_live_and_final_unmap_gates() {
    eprintln!("SKIP PWR-600 live/final-unmap gates require native APFS");
}

#[cfg(debug_assertions)]
#[test]
fn crashed_writers_leave_their_locks_and_fresh_processes_can_recover() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    initialize(root, "sha1", "files")?;
    checkout_fixture(root)?;
    let tip = commit(root, "before crashes")?;

    let index = fs::read(root.join(".git/index"))?;
    let file = root.join("dir/file name");
    fs::write(&file, b"locally edited\n")?;
    let args = ["checkout-index", "-fu", "--", "dir/file name"];
    let crashed = native(root)
        .env("RGIT_FAILPOINT", "checkout-index.before-index")
        .args(args)
        .output()?;
    assert!(!crashed.status.success(), "{crashed:?}");
    assert_eq!(fs::read(root.join(".git/index"))?, index);
    assert_eq!(fs::read(&file)?, b"indexed\r\n");
    let lock = root.join(".git/index.lock");
    let held = fs::read(&lock)?;
    assert!(!native(root).args(args).output()?.status.success());
    assert_eq!(fs::read(&lock)?, held);
    fs::remove_file(lock)?;
    success(native(root).args(args).output()?)?;

    let input = format!("create refs/heads/crashed {tip}\n");
    let args = ["refs", "update", "--stdin"];
    let before = references(root)?;
    let mut command = native(root);
    command.env("RGIT_FAILPOINT", "update-ref.prepared");
    assert!(!stream(command, &args, input.as_bytes())?.status.success());
    assert_eq!(references(root)?, before);
    let lock = root.join(".git/refs/heads/crashed.lock");
    let held = fs::read(&lock)?;
    assert!(
        !stream(native(root), &args, input.as_bytes())?
            .status
            .success()
    );
    assert_eq!(fs::read(&lock)?, held);
    assert!(!root.join(".git/HEAD.lock").exists());
    for name in [
        ".git/HEAD.lock",
        ".git/packed-refs.lock",
        ".git/refs/heads/crashed.lock",
    ] {
        let path = root.join(name);
        if path.is_file() {
            fs::remove_file(path)?;
        }
    }
    success(stream(native(root), &args, input.as_bytes())?)?;

    let (_, mut ids) = make_pack(root, "first", 2)?;
    ids.extend(make_pack(root, "second", 3)?.1);
    let args = ["repack", "--geometric=2", "-d", "--write-midx"];
    let crashed = native(root)
        .env("RGIT_FAILPOINT", "maintenance.before-prune")
        .args(args)
        .output()?;
    assert!(!crashed.status.success(), "{crashed:?}");
    git(root, &["multi-pack-index", "verify"])?;
    for id in ids {
        assert_eq!(git(root, &["cat-file", "-t", &id])?.stdout, b"blob\n");
    }
    let lock = root.join(".git/objects/rgit-maintenance.lock");
    assert!(!lock.exists());
    let midx = root.join(".git/objects/pack/multi-pack-index.lock");
    let held = fs::read(&midx)?;
    assert!(!native(root).args(args).output()?.status.success());
    assert_eq!(fs::read(&midx)?, held);
    fs::remove_file(midx)?;
    success(native(root).args(args).output()?)?;
    git(root, &["fsck", "--strict", "--no-dangling"])?;
    Ok(())
}
