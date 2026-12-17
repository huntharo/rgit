//! Clean-room interoperability and publication oracles for pack plumbing.

#[allow(unused_imports)]
use crate::support;

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use support::{Result, git, git_command, same};

const HASHES: [&str; 2] = ["sha1", "sha256"];
const BACKENDS: [&str; 2] = ["files", "reftable"];

fn init(root: &Path, hash: &str, backend: &str) -> Result<bool> {
    let output = git_command(root)
        .args([
            "init",
            "-b",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            backend,
        ])
        .output()?;
    if output.status.success() {
        Ok(true)
    } else if std::env::var_os("CI").is_none()
        && String::from_utf8_lossy(&output.stderr).contains("unknown option")
    {
        if backend == "files" {
            git(root, &["init", "-b", "main", "--object-format", hash])?;
            Ok(true)
        } else {
            eprintln!("SKIP {hash}/{backend}: C Git has no reftable support");
            Ok(false)
        }
    } else {
        Err(format!("init {hash}/{backend}: {output:?}").into())
    }
}

fn git_reads_midx_v2(root: &Path) -> Result<bool> {
    let version = git(root, &["--version"])?;
    let text = std::str::from_utf8(&version.stdout)?;
    let mut numerals = text
        .split_whitespace()
        .nth(2)
        .ok_or("C Git version")?
        .split('.');
    let major: u32 = numerals.next().ok_or("C Git major version")?.parse()?;
    let minor: u32 = numerals.next().ok_or("C Git minor version")?.parse()?;
    Ok((major, minor) >= (2, 54))
}

fn native(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command
        .current_dir(root)
        .arg("-C")
        .arg(root)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
    command
}

fn stream(mut command: Command, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("stdin pipe")?;
    std::thread::scope(|scope| -> Result<Output> {
        // A pack writer can report an error before consuming all input.
        let write = scope.spawn(move || stdin.write_all(input));
        let output = child.wait_with_output()?;
        let sent = write.join().map_err(|_| "stdin writer panicked")?;
        if output.status.success() {
            sent?;
        }
        Ok(output)
    })
}

fn ok(command: &mut Command, args: &[&str]) -> Result<Output> {
    let output = command.args(args).output()?;
    assert!(output.status.success(), "{args:?}: {output:?}");
    Ok(output)
}

fn commit(root: &Path, name: &str, data: &[u8], message: &str) -> Result {
    fs::write(root.join(name), data)?;
    git(root, &["add", name])?;
    git(root, &["commit", "-m", message])?;
    Ok(())
}

fn rev(root: &Path, spec: &str) -> Result<Vec<u8>> {
    Ok(git(root, &["rev-parse", spec])?.stdout)
}

fn seed(root: &Path) -> Result {
    let mut state = 1u64;
    let mut body: Vec<_> = (0..50_000)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect();
    for i in 0..5 {
        body[128] = i;
        commit(root, "blob", &body, &format!("version {i}"))?;
    }
    git(root, &["tag", "-a", "v1", "-m", "annotated", "HEAD~2"])?;
    Ok(())
}

#[test]
fn pack_plumbing_matches_c_git_across_layouts() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let temp = tempfile::tempdir()?;
            let source = dunce::canonicalize(temp.path())?;
            if !init(&source, hash, backend)? {
                continue;
            }
            seed(&source)?;
            for args in [
                &["count-objects"][..],
                &["count-objects", "-v"],
                &["count-objects", "-vH"],
                &["cat-file", "--batch-check", "--batch-all-objects"],
                &["rev-list", "--objects", "--count", "HEAD"],
            ] {
                same(&source, args)?;
            }
            let result = stream(
                native(&source),
                &[
                    "pack-objects",
                    "--stdout",
                    "--delta-base-offset",
                    "--revs",
                    "--all",
                ],
                b"",
            )?;
            assert!(result.status.success(), "{result:?}");
            let bytes = result.stdout;
            fs::write(source.join("fixture.pack"), &bytes)?;
            let verified = git(&source, &["index-pack", "--strict", "fixture.pack"])?;
            let expected = fs::read(source.join("fixture.idx"))?;
            fs::remove_file(source.join("fixture.idx"))?;
            let indexed = ok(
                &mut native(&source),
                &[
                    "index-pack",
                    "--strict",
                    "-o",
                    "fixture.idx",
                    "fixture.pack",
                ],
            )?;
            assert_eq!(indexed.stdout, verified.stdout);
            assert_eq!(expected, fs::read(source.join("fixture.idx"))?);
            let verbose = ok(&mut native(&source), &["verify-pack", "-v", "fixture.pack"])?;
            assert!(String::from_utf8_lossy(&verbose.stdout).contains("chain length"));
            same(&source, &["verify-pack", "-v", "fixture.idx"])?;
            same(&source, &["verify-pack", "-s", "fixture.idx"])?;

            let receiver_tmp = tempfile::tempdir()?;
            let receiver = dunce::canonicalize(receiver_tmp.path())?;
            assert!(init(&receiver, hash, backend)?);
            let dry = stream(
                native(&receiver),
                &["unpack-objects", "-n", "-q", "--strict"],
                &bytes,
            )?;
            assert!(dry.status.success(), "{dry:?}");
            assert!(
                ok(
                    &mut native(&receiver),
                    &["cat-file", "--batch-check", "--batch-all-objects"]
                )?
                .stdout
                .is_empty()
            );
            let unpacked = stream(
                native(&receiver),
                &["unpack-objects", "-q", "--strict"],
                &bytes,
            )?;
            assert!(unpacked.status.success(), "{unpacked:?}");
            let imported = stream(
                native(&receiver),
                &["index-pack", "--stdin", "--strict"],
                &bytes,
            )?;
            assert!(imported.status.success(), "{imported:?}");
            assert_eq!(
                imported.stdout,
                [b"pack\t".as_slice(), &verified.stdout].concat()
            );
            for args in [
                &["count-objects", "-v"][..],
                &["count-objects", "-vH"],
                &["cat-file", "--batch", "--batch-all-objects"],
            ] {
                same(&receiver, args)?;
                if args[0] == "cat-file" {
                    assert_eq!(git(&receiver, args)?.stdout, git(&source, args)?.stdout);
                }
            }

            let named = stream(
                native(&source),
                &["pack-objects", "written", "-q"],
                &rev(&source, "HEAD")?,
            )?;
            assert!(named.status.success(), "{named:?}");
            let named_path = format!("written-{}.idx", String::from_utf8(named.stdout)?.trim());
            git(&source, &["verify-pack", &named_path])?;

            ok(&mut native(&receiver), &["multi-pack-index", "write"])?;
            let midx = receiver.join(".git/objects/pack/multi-pack-index");
            assert_eq!(fs::read(&midx)?.get(..5), Some(b"MIDX\x02".as_slice()));
            ok(&mut native(&receiver), &["multi-pack-index", "verify"])?;
            if !git_reads_midx_v2(&receiver)? {
                eprintln!("SKIP C Git MIDX v2 verification {hash}/{backend}: Git older than 2.54");
                fs::remove_file(midx)?;
                git(&receiver, &["multi-pack-index", "write"])?;
                ok(&mut native(&receiver), &["multi-pack-index", "verify"])?;
            }
            git(&receiver, &["multi-pack-index", "verify"])?;
            git(&receiver, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn rebase_and_cherry_selection_match_c_git_across_layouts() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let left = tempfile::tempdir()?;
            let right = tempfile::tempdir()?;
            let expected = dunce::canonicalize(left.path())?;
            let actual = dunce::canonicalize(right.path())?;
            if !init(&expected, hash, backend)? {
                continue;
            }
            assert!(init(&actual, hash, backend)?);
            for root in [&expected, &actual] {
                commit(root, "mapped", b"unchanged\n", "root")?;
                git(root, &["branch", "base"])?;
                git(root, &["switch", "-c", "topic"])?;
                commit(root, "topic", b"change\n", "topic")?;
                git(root, &["branch", "stacked"])?;
                git(root, &["commit", "--allow-empty", "-m", "empty"])?;
                git(root, &["switch", "main"])?;
                commit(root, "upstream", b"new base\n", "upstream")?;
                git(root, &["switch", "-c", "equivalent", "base"])?;
                commit(root, "topic", b"change\n", "equivalent")?;
                git(root, &["switch", "main"])?;
            }
            for args in [
                &[
                    "rev-list",
                    "--left-right",
                    "--cherry-mark",
                    "topic...equivalent",
                ][..],
                &[
                    "rev-list",
                    "--count",
                    "--left-right",
                    "--cherry-mark",
                    "topic...equivalent",
                ],
                &[
                    "rev-list",
                    "--objects",
                    "--cherry-pick",
                    "topic...equivalent",
                ],
            ] {
                same(&actual, args)?;
            }
            let args = [
                "rebase",
                "--keep-empty",
                "--update-refs",
                "--onto",
                "main",
                "base",
                "topic",
            ];
            git(&expected, &args)?;
            ok(&mut native(&actual), &args)?;
            for spec in ["HEAD", "HEAD~1", "HEAD~2", "stacked"] {
                assert_eq!(
                    rev(&actual, spec)?,
                    rev(&expected, spec)?,
                    "{hash}/{backend} {spec}"
                );
            }
            ok(&mut native(&actual), &["rebase", "--root"])?;
            assert_eq!(rev(&actual, "HEAD^{tree}")?, rev(&expected, "HEAD^{tree}")?);
            assert_eq!(
                git(&actual, &["rev-list", "--count", "HEAD"])?.stdout,
                b"4\n"
            );
            git(&actual, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn pack_publication_retries_preserve_foreign_locks_and_exact_object_contents() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let temp = tempfile::tempdir()?;
            let source = dunce::canonicalize(temp.path())?;
            if !init(&source, hash, backend)? {
                continue;
            }
            commit(&source, "object", b"verified content\n", "fixture")?;
            let output = stream(
                git_command(&source),
                &["pack-objects", "--stdout", "--all"],
                b"",
            )?;
            assert!(output.status.success());
            let receiver = source.join("receiver");
            fs::create_dir(&receiver)?;
            assert!(init(&receiver, hash, backend)?);
            let output_path = receiver.join("fixture.pack");
            fs::write(&output_path, &output.stdout)?;

            let mut cmd = native(&receiver);
            let interrupted = cmd
                .env("RGIT_FAILPOINT", "pack-plumbing.before-index:error")
                .args(["index-pack", "fixture.pack"])
                .output()?;
            assert!(!interrupted.status.success());
            assert!(!receiver.join("fixture.idx").exists());
            let lock = receiver.join("fixture.idx.lock");
            fs::write(&lock, b"foreign")?;
            assert!(
                !native(&receiver)
                    .args(["index-pack", "fixture.pack"])
                    .output()?
                    .status
                    .success()
            );
            assert_eq!(fs::read(&lock)?, b"foreign");
            fs::remove_file(lock)?;
            ok(&mut native(&receiver), &["index-pack", "fixture.pack"])?;

            let mut cmd = native(&receiver);
            cmd.env("RGIT_FAILPOINT", "pack-plumbing.loose-published:error");
            let partial = stream(cmd, &["unpack-objects", "--strict"], &output.stdout)?;
            assert!(!partial.status.success());
            assert!(
                stream(
                    native(&receiver),
                    &["unpack-objects", "--strict"],
                    &output.stdout
                )?
                .status
                .success()
            );
            let mut writer = native(&receiver);
            writer.env("RGIT_FAILPOINT", "pack-plumbing.before-index:error");
            let id = rev(&source, "HEAD")?;
            let args = ["pack-objects", "retry"];
            assert!(!stream(writer, &args, &id)?.status.success());
            let named = stream(native(&receiver), &args, &id)?;
            assert!(named.status.success(), "{named:?}");
            let index = format!("retry-{}.idx", std::str::from_utf8(&named.stdout)?.trim());
            git(&receiver, &["verify-pack", &index])?;

            let imported = stream(
                native(&receiver),
                &["index-pack", "--stdin"],
                &output.stdout,
            )?;
            assert!(imported.status.success(), "{imported:?}");
            let interrupted = native(&receiver)
                .env("RGIT_FAILPOINT", "pack-plumbing.before-midx:error")
                .args(["multi-pack-index", "write"])
                .output()?;
            assert!(!interrupted.status.success());
            let midx = receiver.join(".git/objects/pack/multi-pack-index");
            assert!(!midx.exists());
            ok(&mut native(&receiver), &["multi-pack-index", "write"])?;
            ok(&mut native(&receiver), &["multi-pack-index", "verify"])?;
            if !git_reads_midx_v2(&receiver)? {
                fs::remove_file(midx)?;
            }
            git(&receiver, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn interrupted_rebase_ref_publication_resumes_with_cas() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            for interactive in [false, true] {
                let temp = tempfile::tempdir()?;
                let root = dunce::canonicalize(temp.path())?;
                if !init(&root, hash, backend)? {
                    continue;
                }
                commit(&root, "base", b"base\n", "base")?;
                git(&root, &["switch", "-c", "topic"])?;
                commit(&root, "topic", b"new\n", "topic")?;
                git(&root, &["branch", "stacked"])?;
                commit(&root, "tip", b"tip\n", "tip")?;
                git(&root, &["switch", "main"])?;
                commit(&root, "main", b"new base\n", "main")?;
                let prior = rev(&root, "stacked")?;
                let main = rev(&root, "main")?;
                let mut rebase = vec!["rebase"];
                if interactive {
                    rebase.push("-i");
                }
                rebase.extend(["--update-refs", "main", "topic"]);
                let interrupted = native(&root)
                    .env("GIT_SEQUENCE_EDITOR", ":")
                    .env(
                        "RGIT_FAILPOINT",
                        "integration.rebase-before-update-refs:error",
                    )
                    .args(rebase)
                    .output()?;
                assert_eq!(interrupted.status.code(), Some(128), "{interrupted:?}");
                assert_eq!(rev(&root, "stacked")?, prior);
                git(&root, &["branch", "-f", "stacked", "main"])?;
                let refused = native(&root).args(["rebase", "--continue"]).output()?;
                assert_eq!(refused.status.code(), Some(128), "{refused:?}");
                assert_eq!(rev(&root, "stacked")?, main);
                git(
                    &root,
                    &[
                        "branch",
                        "-f",
                        "stacked",
                        std::str::from_utf8(&prior)?.trim(),
                    ],
                )?;

                let crashed = native(&root)
                    .env("RGIT_FAILPOINT", "integration.rebase-after-update-refs")
                    .args(["rebase", "--continue"])
                    .output()?;
                assert!(!crashed.status.success());
                assert_ne!(rev(&root, "stacked")?, prior);
                // The child has exited. Only its operation guard remains owned by
                // the interrupted process after the committed ref batch.
                assert!(!root.join(".git/worktrees.rgit.lock").exists());
                ok(&mut native(&root), &["rebase", "--continue"])?;
                assert_eq!(rev(&root, "stacked")?, rev(&root, "HEAD^")?);
                assert_eq!(
                    git(&root, &["symbolic-ref", "HEAD"])?.stdout,
                    b"refs/heads/topic\n"
                );
                assert!(!root.join(".git/rgit-integration").exists());
                git(&root, &["fsck", "--strict"])?;
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_pack_and_rebase_live_and_final_unmap() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for phase in ["live", "final-unmap"] {
        for hash in HASHES {
            for backend in BACKENDS {
                let temp = tempfile::tempdir()?;
                let root = dunce::canonicalize(temp.path())?;
                if !init(&root, hash, backend)? {
                    continue;
                }
                commit(&root, "mapped", b"tracked and clean\n", "root")?;
                git(&root, &["switch", "-c", "topic"])?;
                commit(&root, "side", b"side\n", "side")?;
                git(&root, &["branch", "stacked"])?;
                let head = rev(&root, "HEAD")?;
                let index = fs::read(root.join(".git/index"))?;
                let output = Command::new("python3")
                    .current_dir(&root)
                    .arg(&helper)
                    .arg(&root)
                    .arg(phase)
                    .arg("::command::")
                    .arg(env!("CARGO_BIN_EXE_rgit"))
                    .arg("-C")
                    .arg(&root)
                    .args(["rebase", "--root", "--keep-empty", "--update-refs"])
                    .arg("::command::")
                    .arg(env!("CARGO_BIN_EXE_rgit"))
                    .arg("-C")
                    .arg(&root)
                    .args(["pack-objects", "export", "--revs", "--all"])
                    .output()?;
                assert!(output.status.success(), "{output:?}");
                let log = std::str::from_utf8(&output.stdout)?;
                if log.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                    eprintln!("{log}");
                    continue;
                }
                assert!(
                    log.contains("STATUS PASS APFS")
                        && log.contains("RESULT 128 ")
                        && log.contains("RESULT 0 "),
                    "{log}"
                );
                assert_eq!(head, rev(&root, "HEAD")?);
                assert_eq!(head, rev(&root, "stacked")?);
                assert_eq!(index, fs::read(root.join(".git/index"))?);
                assert!(!root.join(".git/rgit-integration").exists());

                let named = fs::read_dir(&root)?
                    .collect::<std::io::Result<Vec<_>>>()?
                    .into_iter()
                    .filter_map(|entry| entry.file_name().into_string().ok())
                    .find(|name| name.starts_with("export-") && name.ends_with(".idx"))
                    .ok_or("mapped pack export index")?;
                git(&root, &["verify-pack", &named])?;

                let pack = stream(
                    git_command(&root),
                    &["pack-objects", "--stdout", "--all"],
                    b"",
                )?;
                assert!(pack.status.success());
                fs::write(root.join("mapped"), &pack.stdout)?;
                let packed = stream(
                    native(&root),
                    &["index-pack", "--stdin", "--strict"],
                    &pack.stdout,
                )?;
                assert!(packed.status.success(), "{packed:?}");
                let id = std::str::from_utf8(&packed.stdout)?
                    .trim()
                    .strip_prefix("pack\t")
                    .ok_or("pack id")?;
                let pack_path = root.join(format!(".git/objects/pack/pack-{id}.pack"));
                fs::remove_file(root.join("mapped"))?;
                fs::hard_link(&pack_path, root.join("mapped"))?;
                let output = Command::new("python3").current_dir(&root).arg(&helper).arg(&root).arg(phase)
                    .arg("::command::").arg(env!("CARGO_BIN_EXE_rgit")).arg("-C").arg(&root)
                    .args(["index-pack", "-o", "mapped.idx", "mapped"])
                    .arg("::command::").arg(env!("CARGO_BIN_EXE_rgit")).arg("-C").arg(&root)
                    .args(["multi-pack-index", "write"])
                    .args(["::command::", "python3", "-c",
                        "import subprocess, sys; sys.exit(subprocess.run(sys.argv[1:], stdin=open('mapped', 'rb')).returncode)"])
                    .arg(env!("CARGO_BIN_EXE_rgit")).arg("-C").arg(&root)
                    .args(["unpack-objects", "--strict"])
                    .output()?;
                assert!(output.status.success(), "{output:?}");
                let log = std::str::from_utf8(&output.stdout)?;
                assert!(log.contains("STATUS PASS APFS"), "{log}");
                assert_eq!(
                    log.lines()
                        .filter(|line| line.starts_with("RESULT 128 "))
                        .count(),
                    3,
                    "{log}"
                );
                assert!(!root.join("mapped.idx").exists());
                assert!(!root.join(".git/objects/pack/multi-pack-index").exists());
                assert_eq!(head, rev(&root, "HEAD")?);
                fs::write(&pack_path, &pack.stdout)?;
                git(&root, &["fsck", "--strict"])?;
                eprintln!("PASS native APFS pack plumbing and rebase {hash}/{backend} {phase}");
            }
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[test]
fn native_apfs_pack_and_rebase_live_and_final_unmap() {
    eprintln!("SKIP pack plumbing and advanced rebase live/final-unmap requires native APFS");
}

#[test]
fn standalone_indexing_and_garbage_counts_match_c_git() -> Result {
    let fixture = tempfile::tempdir()?;
    let root = dunce::canonicalize(fixture.path())?;
    let repo = root.join("repo");
    fs::create_dir(&repo)?;
    assert!(init(&repo, "sha1", "files")?);
    let id = stream(
        git_command(&repo),
        &["hash-object", "-w", "--stdin"],
        b"one",
    )?;
    assert!(id.status.success());
    let pack = stream(
        git_command(&repo),
        &["pack-objects", "--stdout"],
        &id.stdout,
    )?;
    assert!(pack.status.success());

    fs::write(root.join("outside.pack"), &pack.stdout)?;
    let args = ["index-pack", "--strict", "outside.pack"];
    let expected = git(&root, &args)?;
    let index = root.join("outside.idx");
    let expected_index = fs::read(&index)?;
    let refreshed = ok(&mut native(&root), &args)?;
    assert_eq!(refreshed.stdout, expected.stdout);
    assert_eq!(fs::read(&index)?, expected_index);

    let stale = root.join("stale.idx");
    fs::write(&stale, b"stale index")?;
    // Use a read-only destination whose contents differ from the new index.
    // Hold a second name to ensure replacement never changes the old inode.
    let output = root.join("output.idx");
    fs::hard_link(&stale, &output)?;
    let mut permissions = fs::metadata(&stale)?.permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&stale, permissions)?;
    let actual = ok(
        &mut native(&root),
        &["index-pack", "--strict", "-o", "output.idx", "outside.pack"],
    )?;
    assert_eq!(actual.stdout, expected.stdout);
    assert_eq!(fs::read(&output)?, expected_index);
    assert_eq!(fs::read(&stale)?, b"stale index");
    assert!(fs::metadata(&stale)?.permissions().readonly());
    assert_eq!(fs::read(root.join("outside.pack"))?, pack.stdout);
    same(&root, &["verify-pack", "-v", "outside.idx"])?;
    let custom = stream(
        native(&repo),
        &["index-pack", "--stdin", "-o", "custom.idx"],
        &pack.stdout,
    )?;
    assert!(custom.status.success(), "{custom:?}");
    let pack_dir = repo.join(".git/objects/pack");
    assert_eq!(fs::read_dir(&pack_dir)?.count(), 1);
    let stem = std::str::from_utf8(&custom.stdout)?
        .trim()
        .strip_prefix("pack\t")
        .ok_or("pack id")?;
    let data = format!("pack-{stem}.pack");
    assert!(pack_dir.join(data).is_file());
    assert_eq!(
        fs::read(repo.join("custom.idx"))?,
        fs::read(root.join("outside.idx"))?
    );
    fs::write(pack_dir.join("multi-pack-index-extra"), b"x")?;
    let fanout = repo.join(".git/objects/ab");
    fs::create_dir_all(&fanout)?;
    fs::write(fanout.join("invalid-loose-object"), [0; 1400])?;
    let args = ["count-objects", "-vH"];
    let expected = git(&repo, &args)?;
    let actual = ok(&mut native(&repo), &args)?;
    assert_eq!(actual.stdout, expected.stdout);
    Ok(())
}

// upstream=t3424
#[test]
fn rebase_onto_omits_patches_already_applied_upstream() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let oracle = tempfile::tempdir()?;
            let trial = tempfile::tempdir()?;
            let expected = dunce::canonicalize(oracle.path())?;
            let actual = dunce::canonicalize(trial.path())?;
            if !init(&expected, hash, backend)? {
                continue;
            }
            assert!(init(&actual, hash, backend)?);
            for root in [&expected, &actual] {
                commit(root, "base", b"base\n", "base")?;
                git(root, &["switch", "-qc", "upstream"])?;
                commit(root, "shared", b"same patch\n", "upstream patch")?;
                git(root, &["switch", "-qc", "topic", "main"])?;
                commit(root, "shared", b"same patch\n", "topic copy of patch")?;
                commit(root, "topic", b"topic only\n", "topic only")?;
                git(root, &["switch", "-qc", "destination", "main"])?;
                commit(root, "destination", b"destination\n", "destination")?;
            }
            let args = ["rebase", "--onto", "destination", "upstream", "topic"];
            git(&expected, &args)?;
            ok(&mut native(&actual), &args)?;
            let snapshot = |root: &Path| {
                git(root, &["log", "--format=%s", "destination..topic"]).map(|out| out.stdout)
            };
            assert_eq!(snapshot(&expected)?, b"topic only\n");
            assert_eq!(snapshot(&actual)?, snapshot(&expected)?, "{hash}/{backend}");
            assert_eq!(
                rev(&actual, "topic^{tree}")?,
                rev(&expected, "topic^{tree}")?
            );
            git(&actual, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}
