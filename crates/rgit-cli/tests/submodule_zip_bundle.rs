//! Independent Git and ZIP reader oracles for PWR-402.

#[allow(unused_imports)]
use crate::support;

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use support::{Result, git, git_command, rgit};

fn init(root: &Path, hash: &str, refs: &str) -> Result<bool> {
    fs::create_dir_all(root)?;
    let format = format!("--ref-format={refs}");
    let object = format!("--object-format={hash}");
    let mut args = vec!["init", "-b", "main", &object];
    if refs == "reftable" {
        args.push(&format);
    }
    let result = git_command(root).args(&args).output()?;
    if !result.status.success()
        && refs == "reftable"
        && std::env::var_os("CI").is_none()
        && String::from_utf8_lossy(&result.stderr).contains("unknown option")
    {
        eprintln!("SKIP {hash}/{refs}: C Git lacks reftable");
        return Ok(false);
    }
    assert!(result.status.success(), "{result:?}");
    Ok(true)
}

// Submodule transports follow Git's protocol policy: a local `file`
// transport started by a submodule needs a protected allow rule.
const ALLOW_FILE: [&str; 2] = ["-c", "protocol.file.allow=always"];

fn run(root: &Path, args: &[&str], code: i32) -> Result<Output> {
    let args = [&ALLOW_FILE[..], args].concat();
    let output = rgit(root, &args)?;
    assert_eq!(output.status.code(), Some(code), "{args:?}: {output:?}");
    Ok(output)
}

fn commit(root: &Path, data: &[u8]) -> Result<String> {
    fs::write(root.join("mapped"), data)?;
    git(root, &["add", "mapped"])?;
    git(root, &["commit", "-m", "fixture"])?;
    rev(root)
}

fn rev(root: &Path) -> Result<String> {
    Ok(
        String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
            .trim()
            .to_owned(),
    )
}

fn native_fixture() -> Result<(tempfile::TempDir, PathBuf)> {
    let tmp = tempfile::tempdir()?;
    let root = dunce::canonicalize(tmp.path())?;
    Ok((tmp, root))
}

#[test]
fn submodule_lifecycle_interoperates_with_c_git_across_hashes_and_refs() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let (_tmp, root) = native_fixture()?;
            let project = root.join("project");
            let remote = root.join("remote");
            let mirror = root.join("mirror");
            if !init(&project, hash, refs)? {
                continue;
            }
            init(&remote, hash, refs)?;
            let base = commit(&remote, b"base\n")?;
            git(&remote, &["branch", "pin"])?;
            let tip = commit(&remote, b"tip\n")?;
            let path = "vendor/source";
            let child = project.join(path);
            let url = if cfg!(windows) {
                format!(
                    "file:///{}",
                    remote.display().to_string().replace('\\', "/")
                )
            } else {
                format!("file://{}", remote.display())
            };
            run(
                &project,
                &[
                    "submodule",
                    "add",
                    "-b",
                    "pin",
                    "--name",
                    "source",
                    &url,
                    path,
                ],
                0,
            )?;
            let stage = String::from_utf8(git(&project, &["ls-files", "--stage"])?.stdout)?;
            assert!(
                stage.contains(&format!("160000 {base} 0\t{path}\n")),
                "{stage}"
            );
            assert!(stage.contains("\t.gitmodules\n"), "{stage}");
            assert_eq!(rev(&child)?, base);
            assert_eq!(
                git(&child, &["symbolic-ref", "HEAD"])?.stdout,
                b"refs/heads/pin\n"
            );
            assert!(child.join(".git").is_file());
            assert!(project.join(".git/modules/source/config").is_file());
            assert_eq!(git(&child, &["status", "--porcelain"])?.stdout, b"");
            git(&project, &["commit", "-m", "submodule"])?;
            git(&project, &["fsck", "--strict"])?;

            fs::write(child.join("mapped"), b"local\n")?;
            let config_before = fs::read(project.join(".git/config"))?;
            run(&project, &["submodule", "deinit", path], 128)?;
            assert_eq!(fs::read(child.join("mapped"))?, b"local\n");
            assert_eq!(fs::read(project.join(".git/config"))?, config_before);
            run(&project, &["submodule", "deinit", "-f", "--all"], 0)?;
            assert_eq!(fs::read_dir(&child)?.count(), 0);
            assert!(project.join(".git/modules/source/config").is_file());
            run(&project, &["submodule", "init", "--", path], 0)?;
            run(&project, &["submodule", "update", "--", path], 0)?;
            assert_eq!(rev(&child)?, base);
            assert!(
                !git_command(&child)
                    .args(["symbolic-ref", "-q", "HEAD"])
                    .status()?
                    .success()
            );
            assert_eq!(fs::read(child.join("mapped"))?, b"base\n");

            fs::create_dir(&mirror)?;
            git(
                &mirror,
                &[
                    "clone",
                    "--quiet",
                    remote.to_str().ok_or("remote path")?,
                    ".",
                ],
            )?;
            git(&mirror, &["branch", "-f", "pin", &tip])?;
            git(
                &project,
                &[
                    "config",
                    "-f",
                    ".gitmodules",
                    "submodule.source.url",
                    mirror.to_str().ok_or("mirror path")?,
                ],
            )?;
            run(
                &project,
                &["submodule", "sync", "--recursive", "--", path],
                0,
            )?;
            for (root, key) in [
                (&project, "submodule.source.url"),
                (&child, "remote.origin.url"),
            ] {
                assert_eq!(
                    String::from_utf8(git(root, &["config", "--local", "--get", key])?.stdout)?
                        .trim(),
                    mirror.to_str().ok_or("mirror path")?
                );
            }
            run(
                &project,
                &["submodule", "update", "--remote", "--recursive", "--", path],
                0,
            )?;
            assert_eq!(rev(&child)?, tip);
            assert_eq!(fs::read(child.join("mapped"))?, b"tip\n");
            git(&child, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn recursive_update_uses_indexed_gitlinks_and_relative_origins() -> Result {
    let (_tmp, root) = native_fixture()?;
    let leaf = root.join("leaf");
    let middle = root.join("middle");
    let project = root.join("project");
    for path in [&leaf, &middle, &project] {
        init(path, "sha1", "files")?;
    }
    let expected = commit(&leaf, b"nested\n")?;
    run(&middle, &["submodule", "add", "../leaf", "inner"], 0)?;
    git(&middle, &["commit", "-m", "nested module"])?;
    run(&project, &["submodule", "add", "../middle", "outer"], 0)?;
    assert!(!project.join("outer/inner/.git").exists());
    run(
        &project,
        &["submodule", "update", "--init", "--recursive"],
        0,
    )?;
    assert_eq!(rev(&project.join("outer/inner"))?, expected);
    assert_eq!(fs::read(project.join("outer/inner/mapped"))?, b"nested\n");
    git(&project.join("outer/inner"), &["fsck", "--strict"])?;
    Ok(())
}

#[test]
fn submodule_refusals_preserve_config_and_index() -> Result {
    let (_tmp, root) = native_fixture()?;
    init(&root, "sha1", "files")?;
    commit(&root, b"parent\n")?;
    let before = fs::read(root.join(".git/config"))?;
    let index = fs::read(root.join(".git/index"))?;
    for (url, name, path) in [
        ("ext::helper", "safe", "safe"),
        ("ftp://example.invalid/path", "safe", "safe"),
        ("-option", "safe", "safe"),
        ("../remote", "../outside", "safe"),
        ("../remote", "safe", "dir/../outside"),
    ] {
        run(
            &root,
            &[
                "submodule",
                "add",
                &format!("--name={name}"),
                "--",
                url,
                path,
            ],
            128,
        )?;
        assert_eq!(fs::read(root.join(".git/config"))?, before);
        assert_eq!(fs::read(root.join(".git/index"))?, index);
        assert!(!root.join(".gitmodules").exists());
        assert!(!root.join(".git/modules").exists());
    }
    #[cfg(unix)]
    {
        let outside = tempfile::tempdir()?;
        std::os::unix::fs::symlink(outside.path(), root.join("symlink"))?;
        run(
            &root,
            &["submodule", "add", "../remote", "symlink/child"],
            128,
        )?;
        assert_eq!(fs::read_dir(outside.path())?.count(), 0);
    }
    Ok(())
}

#[test]
fn zip_records_extract_and_match_git_metadata() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let (_tmp, root) = native_fixture()?;
            let repo = root.join("repo");
            if !init(&repo, hash, refs)? {
                continue;
            }
            fs::create_dir(repo.join("dir"))?;
            fs::write(repo.join("dir/é.txt"), b"data\0".repeat(1_000))?;
            fs::write(repo.join("program"), b"#!/bin/sh\n")?;
            #[cfg(unix)]
            std::os::unix::fs::symlink("program", repo.join("link"))?;
            git(&repo, &["add", "."])?;
            git(&repo, &["update-index", "--chmod=+x", "program"])?;
            git(&repo, &["commit", "-m", "archive"])?;
            let args = ["archive", "--format=zip", "--prefix=dist/", "HEAD"];
            let expected = git_command(&repo).args(args).env("TZ", "UTC").output()?;
            assert!(expected.status.success(), "{expected:?}");
            let actual = run(&repo, &args, 0)?.stdout;
            assert_eq!(run(&repo, &args, 0)?.stdout, actual);
            let ours = root.join("rgit.zip");
            let theirs = root.join("git.zip");
            fs::write(&ours, actual)?;
            fs::write(&theirs, expected.stdout)?;
            let script = r#"
import os, stat, struct, sys, zipfile

def mtime(entry):
    data = entry.extra
    while data:
        field, size = struct.unpack("<HH", data[:4])
        if field == 0x5455:
            assert data[4] & 1
            return struct.unpack("<I", data[5:9])[0]
        data = data[4 + size:]
    raise AssertionError(entry.filename)

with zipfile.ZipFile(sys.argv[1]) as ours, zipfile.ZipFile(sys.argv[2]) as git:
    assert ours.testzip() is None
    assert ours.namelist() == git.namelist()
    assert ours.comment == git.comment
    for entry in ours.infolist():
        name = entry.filename
        other = git.getinfo(name)
        assert mtime(entry) == mtime(other) == 1767225600
        assert entry.date_time == other.date_time
        assert ours.read(name) == git.read(name)
    assert ours.getinfo("dist/program").external_attr >> 16 == 0o100755
    assert ours.getinfo("dist/dir/é.txt").compress_type == zipfile.ZIP_DEFLATED
    if os.name != "nt":
        assert stat.S_ISLNK(ours.getinfo("dist/link").external_attr >> 16)
        assert ours.getinfo("dist/link").external_attr == git.getinfo("dist/link").external_attr
        assert ours.read("dist/link") == b"program"
    ours.extractall(sys.argv[3])
"#;
            let python = if cfg!(windows) { "python" } else { "python3" };
            let extract = root.join("extract");
            let output = Command::new(python)
                .arg("-X")
                .arg("utf8")
                .arg("-c")
                .arg(script)
                .arg(&ours)
                .arg(&theirs)
                .arg(&extract)
                .output()?;
            assert!(output.status.success(), "{output:?}");
            assert_eq!(
                fs::read(extract.join("dist/dir/é.txt"))?,
                b"data\0".repeat(1_000)
            );
            #[cfg(unix)]
            {
                let out = root.join("unzip");
                let output = Command::new("unzip")
                    .arg("-q")
                    .arg(&ours)
                    .arg("-d")
                    .arg(&out)
                    .output()?;
                assert!(output.status.success(), "{output:?}");
                assert_eq!(fs::read_link(out.join("dist/link"))?, Path::new("program"));
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::metadata(out.join("dist/program"))?.permissions().mode() & 0o777,
                    0o755
                );
            }
        }
    }
    Ok(())
}

#[test]
fn bundle_filters_heads_and_verifies_pack_across_backends() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let (_tmp, root) = native_fixture()?;
            let source = root.join("source");
            let receiver = root.join("receiver");
            if !init(&source, hash, refs)? {
                continue;
            }
            init(&receiver, hash, refs)?;
            let id = commit(&source, b"base\n")?;
            git(&source, &["branch", "side"])?;
            let file = root.join("fixture.bundle");
            let bundle = file.to_str().ok_or("bundle file")?;
            git(&source, &["bundle", "create", bundle, "--all"])?;
            let args = ["bundle", "list-heads", bundle, "refs/heads/side", "missing"];
            assert_eq!(
                run(&receiver, &args, 0)?.stdout,
                git(&source, &args)?.stdout
            );
            assert!(
                run(&receiver, &["bundle", "verify", "-q", bundle], 0)?
                    .stdout
                    .is_empty()
            );
            assert_eq!(
                run(
                    &receiver,
                    &["bundle", "unbundle", bundle, "refs/heads/side"],
                    0
                )?
                .stdout,
                format!("{id} refs/heads/side\n").into_bytes(),
            );
            assert!(
                !git_command(&receiver)
                    .args(["rev-parse", "--verify", "refs/heads/side"])
                    .output()?
                    .status
                    .success()
            );
            assert_eq!(
                git(&receiver, &["show", &format!("{id}:mapped")])?.stdout,
                b"base\n"
            );
            let mut invalid = fs::read(&file)?;
            *invalid.last_mut().ok_or("pack trailer")? ^= 1;
            fs::write(&file, invalid)?;
            run(&receiver, &["bundle", "verify", "--quiet", bundle], 128)?;
            git(&receiver, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn filtered_v3_bundles_exchange_with_git_across_storage_formats() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let (_tmp, root) = native_fixture()?;
            let source = root.join("source");
            if !init(&source, hash, refs)? {
                continue;
            }
            let tip = commit(&source, b"test blob with enough bytes to be filtered\n")?;
            let blob = String::from_utf8(git(&source, &["rev-parse", "HEAD:mapped"])?.stdout)?;
            let tree = String::from_utf8(git(&source, &["rev-parse", "HEAD^{tree}"])?.stdout)?;
            for filter in [
                "blob:none",
                "blob:limit=10",
                "tree:0",
                "blob:limit=200",
                "none",
            ] {
                let path = root.join("data.bundle");
                let file = path.to_str().ok_or("bundle file")?;
                let filter_arg = format!("--filter={filter}");
                let mut args = vec!["bundle", "create", "--version=3", file, "--all"];
                if filter != "none" {
                    args.push(&filter_arg);
                }
                for (i, native_creates) in [true, false].into_iter().enumerate() {
                    match native_creates {
                        true => {
                            run(&source, &args, 0)?;
                        }
                        false => {
                            git(&source, &args)?;
                        }
                    }
                    let contents = fs::read(&path)?;
                    assert!(contents.starts_with(
                        format!("# v3 git bundle\n@object-format={hash}\n").as_bytes()
                    ));
                    let receiver = root.join(format!("receiver-{i}-{filter}").replace(':', "-"));
                    assert!(init(&receiver, hash, refs)?);
                    let verify = ["bundle", "verify", file];
                    assert_eq!(
                        run(&receiver, &verify, 0)?.stdout,
                        git(&receiver, &verify)?.stdout
                    );
                    let heads = ["bundle", "list-heads", file];
                    let advertised = git(&receiver, &heads)?.stdout;
                    assert_eq!(run(&receiver, &heads, 0)?.stdout, advertised);
                    let unbundle = ["bundle", "unbundle", file];
                    let output = match native_creates {
                        true => git(&receiver, &unbundle)?,
                        false => run(&receiver, &unbundle, 0)?,
                    };
                    assert_eq!(output.stdout, advertised);
                    let objects = git(
                        &receiver,
                        &[
                            "cat-file",
                            "--batch-all-objects",
                            "--batch-check=%(objectname)",
                        ],
                    )?;
                    let ids = String::from_utf8(objects.stdout)?;
                    assert!(ids.lines().any(|id| id == tip));
                    assert_eq!(ids.lines().any(|id| id == tree.trim()), filter != "tree:0");
                    assert_eq!(
                        ids.lines().any(|id| id == blob.trim()),
                        matches!(filter, "blob:limit=200" | "none")
                    );
                    let promisor = fs::read_dir(receiver.join(".git/objects/pack"))?
                        .collect::<std::io::Result<Vec<_>>>()?
                        .iter()
                        .any(|entry| {
                            entry
                                .path()
                                .extension()
                                .is_some_and(|ext| ext == "promisor")
                        });
                    assert_eq!(promisor, filter != "none");
                    git(&receiver, &["fsck", "--strict"])?;
                    fs::remove_file(&path)?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn add_resume_keeps_metadata_and_gitlink_in_one_index_publication() -> Result {
    for cut in [
        "submodule.before-worktree",
        "submodule.add-before-publication",
        "submodule.add-before-index",
    ] {
        let (_tmp, root) = native_fixture()?;
        let project = root.join("project");
        let remote = root.join("remote");
        init(&project, "sha1", "files")?;
        init(&remote, "sha1", "files")?;
        commit(&project, b"superproject\n")?;
        let base = commit(&remote, b"module\n")?;
        let args = ["submodule", "add", "../remote", "child"];
        let before = fs::read(project.join(".git/index"))?;
        let output = Command::new(env!("CARGO_BIN_EXE_rgit"))
            .arg("-C")
            .arg(&project)
            .args(ALLOW_FILE)
            .args(args)
            .env("RGIT_FAILPOINT", format!("{cut}:error"))
            .output()?;
        assert_eq!(output.status.code(), Some(128), "{cut}: {output:?}");
        assert_eq!(fs::read(project.join(".git/index"))?, before);
        assert_eq!(
            project.join(".gitmodules").exists(),
            cut == "submodule.add-before-index"
        );
        git(&project, &["fsck", "--strict"])?;
        run(&project, &args, 0)?;
        assert_eq!(rev(&project.join("child"))?, base);
        let staged = git(&project, &["ls-files", "--stage"])?.stdout;
        assert!(staged.ends_with(b"\tmapped\n"), "{staged:?}");
        assert!(
            staged
                .windows(b"\t.gitmodules\n".len())
                .any(|w| w == b"\t.gitmodules\n")
        );
        assert!(
            staged
                .windows(b"\tchild\n".len())
                .any(|w| w == b"\tchild\n")
        );
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn bundle_quarantine_failure_leaves_the_receiver_readable_and_retryable() -> Result {
    for hash in ["sha1", "sha256"] {
        for cut in ["bundle.before-pack-install", "transport.pack-before-index"] {
            let (_tmp, root) = native_fixture()?;
            let source = root.join("source");
            let receiver = root.join("receiver");
            init(&source, hash, "files")?;
            init(&receiver, hash, "files")?;
            let tip = commit(&source, b"pack contents\n")?;
            let bundle = root.join("source.bundle");
            let bundle = bundle.to_str().ok_or("bundle path")?;
            git(&source, &["bundle", "create", bundle, "--all"])?;
            let args = ["bundle", "unbundle", bundle];
            let result = Command::new(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(&receiver)
                .args(args)
                .env("RGIT_FAILPOINT", format!("{cut}:error"))
                .output()?;
            assert_eq!(result.status.code(), Some(128), "{result:?}");
            assert!(result.stdout.is_empty());
            assert_eq!(fs::read_dir(receiver.join(".git/objects/pack"))?.count(), 0);
            assert!(
                !git_command(&receiver)
                    .args(["cat-file", "-e", &tip])
                    .output()?
                    .status
                    .success()
            );
            git(&receiver, &["fsck", "--strict"])?;
            run(&receiver, &args, 0)?;
            assert_eq!(
                git(&receiver, &["show", &format!("{tip}:mapped")])?.stdout,
                b"pack contents\n"
            );
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_live_and_final_unmap_submodule_deinit_refuses_dirty_mapping() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for hash in ["sha1", "sha256"] {
        for phase in ["live", "final-unmap"] {
            let (_tmp, root) = native_fixture()?;
            let project = root.join("project");
            let remote = root.join("remote");
            init(&project, hash, "files")?;
            init(&remote, hash, "files")?;
            commit(&remote, &vec![b'a'; 4096])?;
            run(&project, &["submodule", "add", "../remote", "child"], 0)?;
            commit(&remote, &vec![b'b'; 4096])?;
            let config = fs::read(project.join(".git/config"))?;
            let index = fs::read(project.join(".git/index"))?;
            let child = project.join("child");
            let child_head = rev(&child)?;
            let output = Command::new("python3")
                .arg(&helper)
                .arg(&child)
                .arg(phase)
                .arg("::command::")
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(&project)
                .args(["submodule", "deinit", "child"])
                .arg("::command::")
                .arg(env!("CARGO_BIN_EXE_rgit"))
                .arg("-C")
                .arg(&project)
                .args(ALLOW_FILE)
                .args(["submodule", "update", "--remote", "child"])
                .output()?;
            assert!(output.status.success(), "{output:?}");
            let evidence = String::from_utf8(output.stdout)?;
            if evidence.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                eprintln!("{evidence}");
                continue;
            }
            assert!(evidence.contains("STATUS PASS APFS"), "{evidence}");
            let results: Vec<_> = evidence
                .lines()
                .filter(|line| line.starts_with("RESULT "))
                .collect();
            assert_eq!(results.len(), 2, "{evidence}");
            assert!(
                results.iter().all(|line| line.starts_with("RESULT 128 ")),
                "{evidence}"
            );
            assert_eq!(rev(&child)?, child_head);
            assert_eq!(config, fs::read(project.join(".git/config"))?);
            assert_eq!(index, fs::read(project.join(".git/index"))?);
            assert_eq!(fs::read(child.join("mapped"))?, vec![b'a' ^ 1; 4096]);
        }
    }
    Ok(())
}

#[test]
fn zip_omits_empty_tree_entries_but_accepts_their_pathspecs() -> Result {
    fn tree(root: &Path, rows: &[u8]) -> Result<String> {
        use std::io::Write;
        use std::process::Stdio;
        let mut child = git_command(root)
            .arg("mktree")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        child.stdin.take().ok_or("mktree stdin")?.write_all(rows)?;
        let output = child.wait_with_output()?;
        assert!(output.status.success(), "{output:?}");
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let (_tmp, root) = native_fixture()?;
            if !init(&root, hash, refs)? {
                continue;
            }
            commit(&root, b"payload\n")?;
            let blob = String::from_utf8(git(&root, &["rev-parse", "HEAD:mapped"])?.stdout)?;
            let empty = tree(&root, b"")?;
            let parent = tree(&root, format!("040000 tree {empty}\tempty\n").as_bytes())?;
            let tip = tree(
                &root,
                format!(
                    "040000 tree {parent}\tnested\n100644 blob {}\tpayload\n",
                    blob.trim()
                )
                .as_bytes(),
            )?;
            for paths in [&[][..], &["nested"], &["nested/empty"], &["payload"]] {
                let mut args = vec!["archive", "--format=zip", "--prefix=dist/", &tip];
                if !paths.is_empty() {
                    args.push("--");
                    args.extend(paths);
                }
                let expected = git(&root, &args)?.stdout;
                let actual = run(&root, &args, 0)?.stdout;
                fs::write(root.join("git.zip"), expected)?;
                fs::write(root.join("rgit.zip"), actual)?;
                let python = if cfg!(windows) { "python" } else { "python3" };
                let output = Command::new(python)
                    .current_dir(&root)
                    .args([
                        "-c",
                        "import zipfile; a, b = map(zipfile.ZipFile, ['git.zip', 'rgit.zip']); \
                         assert a.namelist() == b.namelist(), (a.namelist(), b.namelist()); \
                         assert all(a.read(p) == b.read(p) for p in a.namelist())",
                    ])
                    .output()?;
                assert!(
                    output.status.success(),
                    "{hash}/{refs} {paths:?}: {output:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn thin_bundle_requires_base_and_installs_standalone_pack() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let (_tmp, root) = native_fixture()?;
            let source = root.join("source");
            let receiver = root.join("receiver");
            if !init(&source, hash, refs)? {
                continue;
            }
            assert!(init(&receiver, hash, refs)?);
            let mut random = 429u64;
            let mut payload: Vec<_> = (0..64_000)
                .map(|_| {
                    random ^= random << 13;
                    random ^= random >> 7;
                    random ^= random << 17;
                    random as u8
                })
                .collect();
            let base = commit(&source, &payload)?;
            git(&source, &["branch", "base"])?;
            payload[4_096] ^= 1;
            let tip = commit(&source, &payload)?;
            let base_path = root.join("base.bundle");
            let thin_path = root.join("thin.bundle");
            let base_bundle = base_path.to_str().ok_or("base bundle path")?;
            let thin_bundle = thin_path.to_str().ok_or("thin bundle path")?;
            git(&source, &["bundle", "create", base_bundle, "base"])?;
            git(&source, &["bundle", "create", thin_bundle, "base..main"])?;
            assert!(fs::metadata(&thin_path)?.len() < payload.len() as u64 / 2);
            let list = ["bundle", "list-heads", thin_bundle];
            assert_eq!(
                run(&receiver, &list, 0)?.stdout,
                git(&receiver, &list)?.stdout
            );

            for verb in ["verify", "unbundle"] {
                let args = ["bundle", verb, thin_bundle];
                assert!(!git_command(&receiver).args(args).output()?.status.success());
                let failure = run(&receiver, &args, 128)?;
                assert!(
                    String::from_utf8_lossy(&failure.stderr).contains(&base),
                    "{failure:?}"
                );
                assert_eq!(fs::read_dir(receiver.join(".git/objects/pack"))?.count(), 0);
            }

            git(&receiver, &["bundle", "unbundle", base_bundle])?;
            let args = ["bundle", "verify", "-q", thin_bundle];
            git(&receiver, &args)?;
            run(&receiver, &args, 0)?;
            assert_eq!(
                run(&receiver, &["bundle", "unbundle", thin_bundle], 0)?.stdout,
                format!("{tip} refs/heads/main\n").into_bytes()
            );
            assert_eq!(
                git(&receiver, &["show", &format!("{tip}:mapped")])?.stdout,
                payload
            );
            git(&receiver, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}
