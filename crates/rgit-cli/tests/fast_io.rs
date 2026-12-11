#[allow(unused_imports)]
use crate::lifecycle_support;
#[allow(unused_imports)]
use crate::support;

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use support::{Result, git, git_command};

fn rgit(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command
        .arg("-C")
        .arg(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env("GIT_CONFIG_COUNT", "0")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
    command
}

fn feed(mut command: Command, data: &[u8]) -> Result<Output> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing input pipe")?
        .write_all(data)?;
    Ok(child.wait_with_output()?)
}

fn success(output: Output) -> Output {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn init(root: &Path, hash: &str, refs: &str) -> Result<bool> {
    let result = git_command(root)
        .args([
            "init",
            "-b",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            refs,
        ])
        .output()?;
    if !result.status.success() {
        let stderr = String::from_utf8_lossy(&result.stderr);
        if std::env::var_os("CI").is_none()
            && refs == "reftable"
            && (stderr.contains("unknown option") || stderr.contains("unknown ref storage"))
        {
            eprintln!("skipping reftable on Git without reftable init");
            return Ok(false);
        }
        if refs == "files" && stderr.contains("unknown option") {
            git(root, &["init", "-b", "main", "--object-format", hash])?;
            return Ok(true);
        }
        return Err(format!("git init failed: {stderr}").into());
    }
    Ok(true)
}

#[test]
fn fast_streams_round_trip_with_c_git_on_each_hash_and_ref_backend() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let source = tempfile::tempdir()?;
            if !init(source.path(), hash, backend)? {
                continue;
            }
            fs::create_dir(source.path().join("dir"))?;
            fs::write(source.path().join("dir/a file"), b"\x00\xff\n#\ntree\n")?;
            git(source.path(), &["add", "."])?;
            git(source.path(), &["commit", "-m", "root"])?;
            git(source.path(), &["switch", "-c", "side"])?;
            fs::write(source.path().join("side"), b"side")?;
            git(source.path(), &["add", "."])?;
            git(source.path(), &["commit", "-m", "side"])?;
            git(source.path(), &["switch", "main"])?;
            git(source.path(), &["mv", "dir/a file", "a file"])?;
            git(source.path(), &["commit", "-m", "rename"])?;
            git(source.path(), &["merge", "--no-ff", "-m", "merge", "side"])?;
            git(source.path(), &["tag", "-a", "v1", "-m", "annotated"])?;
            git(source.path(), &["tag", "lightweight", "side"])?;

            let want = git(source.path(), &["show-ref"])?.stdout;
            let ours = tempfile::tempdir()?;
            let theirs = tempfile::tempdir()?;
            assert!(init(ours.path(), hash, backend)?);
            assert!(init(theirs.path(), hash, backend)?);

            let stream = git(source.path(), &["fast-export", "--all"])?.stdout;
            let mut import = rgit(ours.path());
            import.args(["fast-import", "--quiet"]);
            success(feed(import, &stream)?);
            assert_eq!(
                git(ours.path(), &["show-ref"])?.stdout,
                want,
                "{hash}/{backend} import"
            );
            git(ours.path(), &["fsck", "--strict"])?;

            let stream = success(
                rgit(source.path())
                    .args(["fast-export", "--all"])
                    .output()?,
            )
            .stdout;
            let mut import = git_command(theirs.path());
            import.args(["fast-import", "--quiet"]);
            success(feed(import, &stream)?);
            assert_eq!(
                git(theirs.path(), &["show-ref"])?.stdout,
                want,
                "{hash}/{backend} export"
            );
            git(theirs.path(), &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn no_data_range_matches_c_git_for_renames_modes_and_symlinks() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let source = tempfile::tempdir()?;
            let root = source.path();
            if !init(root, hash, backend)? {
                continue;
            }
            fs::create_dir(root.join("directory"))?;
            fs::write(root.join("directory/old"), b"rename payload\n")?;
            fs::write(root.join("mode"), b"mode payload\n")?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-m", "base"])?;
            git(root, &["branch", "base"])?;
            git(root, &["mv", "directory/old", "renamed"])?;
            git(root, &["update-index", "--chmod=+x", "mode"])?;
            let mut hash_link = git_command(root);
            hash_link.args(["hash-object", "-w", "--stdin"]);
            let link = success(feed(hash_link, b"renamed")?).stdout;
            let link = format!(
                "120000,{},directory",
                std::str::from_utf8(&link)?.trim_end()
            );
            git(root, &["update-index", "--add", "--cacheinfo", &link])?;
            git(root, &["commit", "-m", "rename and mode"])?;

            for selection in ["--all", "base..main"] {
                let args = ["fast-export", "--no-data", selection];
                let expected = git(root, &args)?.stdout;
                let actual = success(rgit(root).args(args).output()?).stdout;
                let mut snapshots = Vec::new();
                for stream in [expected, actual] {
                    assert!(!stream.split(|&b| b == b'\n').any(|line| line == b"blob"));
                    let destination = tempfile::tempdir()?;
                    assert!(init(destination.path(), hash, backend)?);
                    let objects = source.path().join(".git/objects");
                    let path = objects
                        .to_str()
                        .ok_or("alternate object path is not UTF-8")?;
                    fs::write(
                        destination.path().join(".git/objects/info/alternates"),
                        format!("{path}\n"),
                    )?;
                    let mut import = git_command(destination.path());
                    import.args(["fast-import", "--quiet"]);
                    success(feed(import, &stream)?);
                    git(destination.path(), &["fsck", "--strict"])?;
                    snapshots.push(git(destination.path(), &["show-ref"])?.stdout);
                }
                assert_eq!(snapshots[0], snapshots[1], "{hash}/{backend}/{selection}");
            }
        }
    }
    Ok(())
}

#[test]
fn malformed_streams_keep_the_object_store_private() -> Result {
    let root = tempfile::tempdir()?;
    assert!(init(root.path(), "sha1", "files")?);
    let objects = root.path().join(".git/objects");
    let inventory = || -> Result<Vec<_>> {
        let mut rows = fs::read_dir(&objects)?
            .map(|row| row.map(|entry| entry.file_name()))
            .collect::<std::io::Result<Vec<_>>>()?;
        rows.sort_unstable();
        Ok(rows)
    };
    let before = inventory()?;
    for suffix in [
        b"blob\ndata 134217728\n".as_slice(),
        b"blob\ndata 99999999999999999999999999999999999\n",
        b"blob\ndata 7\nshort",
        b"blob\ndata <<END\nnot terminated\n",
        b"feature export-marks=out\n",
        b"commit refs/heads/main\nauthor invalid\n",
        b"reset refs/heads/main\nfrom :1234\n",
    ] {
        let mut import = rgit(root.path());
        import.arg("fast-import");
        let output = feed(import, &[b"blob\nmark :1\ndata 4\ndata\n", suffix].concat())?;
        assert!(!output.status.success(), "{suffix:?}");
        assert_eq!(inventory()?, before);
        assert!(!root.path().join(".git/refs/heads/main").exists());
    }
    Ok(())
}

#[test]
fn import_replays_checkpoint_marks_and_path_edits() -> Result {
    let source = tempfile::tempdir()?;
    let target = tempfile::tempdir()?;
    for root in [&source, &target] {
        assert!(init(root.path(), "sha1", "files")?);
    }
    let first = b"blob\nmark :1\ndata <<END\n# raw\nEND\ncommit refs/heads/main\nmark :2\ncommitter A <a@example.test> 1700000000 +0000\ndata 4\nroot\nM 644 :1 dir/a\n\ncheckpoint\n";
    let next = b"commit refs/heads/main\nmark :3\ncommitter A <a@example.test> 1700000001 +0000\ndata 4\nnext\nfrom :2\nC dir copy\nR dir/a moved\nD copy/a\nM 644 :1 z\nM 644 inline z\ndata 3\nend\n\ndone\n";
    let mut import = git_command(source.path());
    import.args(["fast-import", "--quiet"]);
    success(feed(import, &[first.as_slice(), next].concat())?);

    let mut import = rgit(target.path());
    import.args(["fast-import", "--quiet", "--export-marks=marks"]);
    success(feed(import, first)?);
    let mut import = rgit(target.path());
    import.args(["fast-import", "--done", "--quiet", "--import-marks=marks"]);
    success(feed(import, next)?);
    assert_eq!(
        git(source.path(), &["show-ref"])?.stdout,
        git(target.path(), &["show-ref"])?.stdout
    );
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn import_failure_after_pack_publication_leaves_ref_unpublished() -> Result {
    let root = tempfile::tempdir()?;
    assert!(init(root.path(), "sha1", "files")?);
    let stream = b"commit refs/heads/main\ncommitter A <a@example.test> 1700000000 +0000\ndata 4\nroot\n\ndone\n";
    let mut import = rgit(root.path());
    import
        .args(["fast-import", "--quiet"])
        .env("RGIT_FAILPOINT", "fast-import.objects-published:error");
    assert!(!feed(import, stream)?.status.success());
    assert!(!root.path().join(".git/refs/heads/main").exists());
    git(root.path(), &["fsck", "--strict"])?;
    let mut import = rgit(root.path());
    import.args(["fast-import", "--quiet"]);
    success(feed(import, stream)?);
    git(root.path(), &["fsck", "--strict"])?;
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn fast_import_aborts_at_quarantine_and_verified_pack_cuts() -> Result {
    for (point, packed) in [
        ("fast-import.before-publication", false),
        ("fast-import.objects-published", true),
    ] {
        let root = tempfile::tempdir()?;
        assert!(init(root.path(), "sha1", "files")?);
        let repo = root.path();
        let stream = b"commit refs/heads/main\ncommitter A <a@example.test> 1700000000 +0000\ndata 4\nroot\n\ndone\n";
        let mut import = rgit(repo);
        import.args(["fast-import", "--quiet"]);
        lifecycle_support::crash::with_failpoint(&mut import, &format!("{point}:abort"));
        lifecycle_support::crash::expect_abort(&feed(import, stream)?, point)?;
        assert!(!repo.join(".git/refs/heads/main").exists());
        assert_eq!(
            fs::read_dir(repo.join(".git/objects/pack"))?
                .filter_map(std::result::Result::ok)
                .any(|entry| entry.path().extension().is_some_and(|ext| ext == "idx")),
            packed
        );
        git(repo, &["fsck", "--strict"])?;
        for path in [".git/packed-refs.lock", ".git/refs/heads/main.lock"] {
            if repo.join(path).exists() {
                fs::remove_file(repo.join(path))?;
            }
        }
        let mut retry = rgit(repo);
        retry.args(["fast-import", "--quiet"]);
        success(feed(retry, stream)?);
        git(repo, &["fsck", "--strict"])?;
        git(repo, &["show-ref", "--verify", "refs/heads/main"])?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_live_and_final_unmap_fast_import_preserves_tracked_bytes() -> Result {
    for phase in ["live", "final-unmap"] {
        let root = tempfile::tempdir()?;
        let root = root.path();
        assert!(init(root, "sha1", "files")?);
        let original = vec![b'x'; 8192];
        fs::write(root.join("mapped"), &original)?;
        git(root, &["add", "mapped"])?;
        git(root, &["commit", "-m", "baseline"])?;
        let stream = root.join(".git/fast-input");
        fs::write(&stream, b"commit refs/heads/incoming\ncommitter A <a@example.test> 1700000000 +0000\ndata 4\nroot\n\ndone\n")?;
        let helper = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/lifecycle_support/apfs_write_gate.py");
        let result = success(
            Command::new("python3")
                .arg("-I")
                .arg(helper)
                .arg(root)
                .arg(phase)
                .env("RGIT_TEST_APFS_STDIN", stream)
                .args(["::command::", env!("CARGO_BIN_EXE_rgit"), "-C"])
                .arg(root)
                .args(["fast-import", "--quiet", "--done"])
                .output()?,
        );
        let log = String::from_utf8(result.stdout)?;
        if log.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
            eprintln!("{log}");
            continue;
        }
        assert!(
            log.contains("STATUS PASS") && log.contains("RESULT 0 "),
            "{log}"
        );
        assert_eq!(
            fs::read(root.join("mapped"))?,
            vec![b'x' ^ 1; original.len()]
        );
        assert_eq!(git(root, &["show", "HEAD:mapped"])?.stdout, original);
        git(root, &["show-ref", "--verify", "refs/heads/incoming"])?;
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn incremental_export_and_signed_tag_policies_match_c_git() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            incremental_export_and_signed_tags(hash, backend)?;
        }
    }
    Ok(())
}

fn incremental_export_and_signed_tags(hash: &str, backend: &str) -> Result {
    let source = tempfile::tempdir()?;
    let target = tempfile::tempdir()?;
    let source = source.path();
    let target = target.path();
    if !init(source, hash, backend)? {
        return Ok(());
    }
    assert!(init(target, hash, backend)?);
    fs::write(source.join("file"), b"one\n")?;
    git(source, &["add", "file"])?;
    git(source, &["commit", "-m", "first"])?;
    let initial = success(
        rgit(source)
            .args(["fast-export", "--all", "--export-marks=marks"])
            .output()?,
    )
    .stdout;
    let mut import = git_command(target);
    import.args(["fast-import", "--quiet", "--export-marks=marks"]);
    success(feed(import, &initial)?);

    fs::write(source.join("file"), b"two\n")?;
    git(source, &["commit", "-am", "second"])?;
    let delta = success(
        rgit(source)
            .args([
                "fast-export",
                "--all",
                "--import-marks=marks",
                "--export-marks=marks",
            ])
            .output()?,
    )
    .stdout;
    assert_eq!(
        delta
            .split(|&byte| byte == b'\n')
            .filter(|line| line.starts_with(b"commit "))
            .count(),
        1
    );
    let mut import = git_command(target);
    import.args(["fast-import", "--quiet", "--import-marks=marks"]);
    success(feed(import, &delta)?);
    let tip = git(source, &["rev-parse", "main"])?.stdout;
    assert_eq!(git(target, &["rev-parse", "main"])?.stdout, tip);

    let raw = format!(
        "object {}\ntype commit\ntag signed\ntagger Test <test@example.invalid> 1700000000 +0000\n\nmessage\n-----BEGIN PGP SIGNATURE-----\nfixture\n-----END PGP SIGNATURE-----\n",
        String::from_utf8_lossy(&tip).trim_end(),
    );
    let mut hash_tag = git_command(source);
    hash_tag.args(["hash-object", "-t", "tag", "-w", "--stdin"]);
    let oid = success(feed(hash_tag, raw.as_bytes())?).stdout;
    git(
        source,
        &[
            "update-ref",
            "refs/tags/signed",
            String::from_utf8_lossy(&oid).trim_end(),
        ],
    )?;

    let aborted = rgit(source).args(["fast-export", "--all"]).output()?;
    assert!(!aborted.status.success());
    for policy in ["strip", "verbatim", "warn-verbatim"] {
        let actual_target = tempfile::tempdir()?;
        let expected_target = tempfile::tempdir()?;
        assert!(init(actual_target.path(), hash, backend)?);
        assert!(init(expected_target.path(), hash, backend)?);
        let flag = format!("--signed-tags={policy}");
        let expected = git(source, &["fast-export", "--all", &flag])?;
        let actual = success(
            rgit(source)
                .args(["fast-export", "--all", &flag])
                .output()?,
        );
        assert_eq!(actual.stderr.is_empty(), policy != "warn-verbatim");
        for (repo, stream) in [
            (actual_target.path(), actual.stdout),
            (expected_target.path(), expected.stdout),
        ] {
            let mut import = git_command(repo);
            import.args(["fast-import", "--quiet"]);
            success(feed(import, &stream)?);
        }
        assert_eq!(
            git(actual_target.path(), &["show-ref"])?.stdout,
            git(expected_target.path(), &["show-ref"])?.stdout,
            "{policy}"
        );
    }
    Ok(())
}
