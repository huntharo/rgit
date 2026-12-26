//! Local endpoint oracles use separate C Git processes and native repositories.

#[allow(unused_imports)]
use crate::support;

use std::{fs, path::Path, process::Output};

use support::{Result, git, git_command, rgit};

fn run(root: &Path, args: &[&str]) -> Result<Output> {
    let output = rgit(root, args)?;
    assert!(
        output.status.success(),
        "rgit {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn ref_id(root: &Path, name: &str) -> Result<String> {
    Ok(
        String::from_utf8(git(root, &["rev-parse", "--verify", name])?.stdout)?
            .trim()
            .to_owned(),
    )
}

pub(super) fn file_url(path: &Path) -> Result<String> {
    let path = path
        .to_str()
        .ok_or("fixture path encoding")?
        .replace('\\', "/");
    let mut url = String::from("file://");
    if !path.starts_with('/') {
        url.push('/');
    }
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.:".contains(&byte) {
            url.push(char::from(byte));
        } else {
            use std::fmt::Write;
            write!(url, "%{byte:02X}")?;
        }
    }
    Ok(url)
}

fn init(root: &Path, name: &str, hash: &str, backend: &str, bare: bool) -> Result {
    let mut args = vec![
        "init",
        "-b",
        "main",
        "--object-format",
        hash,
        "--ref-format",
        backend,
    ];
    if bare {
        args.push("--bare");
    }
    args.push(name);
    git(root, &args)?;
    Ok(())
}

fn commit(root: &Path, revision: &str) -> Result {
    fs::write(root.join("mapped"), revision.repeat(4096))?;
    git(root, &["add", "mapped"])?;
    git(root, &["commit", "-m", revision])?;
    Ok(())
}

#[test]
fn packed_local_clone_copies_the_verified_pack_across_formats() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, "packed", hash, backend, false)?;
            let source = root.join("packed");
            for revision in ["first", "second", "third"] {
                commit(&source, revision)?;
            }
            git(&source, &["tag", "-am", "tagged", "annotated", "HEAD~1"])?;
            git(&source, &["repack", "-ad"])?;
            git(&source, &["prune-packed"])?;
            let source_pack = source.join(".git/objects/pack");
            let names = fs::read_dir(&source_pack)?.collect::<std::io::Result<Vec<_>>>()?;
            let names = names
                .iter()
                .map(|entry| entry.file_name())
                .filter(|name| {
                    matches!(
                        Path::new(name).extension().and_then(|ext| ext.to_str()),
                        Some("idx" | "pack")
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(names.len(), 2);
            let format = format!("--ref-format={backend}");
            run(
                root,
                &[
                    "clone",
                    "--no-hardlinks",
                    "--no-checkout",
                    &format,
                    "./packed",
                    "ours",
                ],
            )?;
            git(
                root,
                &[
                    "clone",
                    "--no-hardlinks",
                    "--no-checkout",
                    &format,
                    "./packed",
                    "git",
                ],
            )?;
            let ours = root.join("ours");
            let cgit = root.join("git");
            for reference in ["HEAD", "origin/main", "refs/tags/annotated^{}"] {
                assert_eq!(ref_id(&ours, reference)?, ref_id(&cgit, reference)?);
            }
            for name in names {
                let original = source_pack.join(&name);
                let copied = ours.join(".git/objects/pack").join(&name);
                assert_eq!(fs::read(&copied)?, fs::read(&original)?);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    assert_ne!(fs::metadata(copied)?.ino(), fs::metadata(original)?.ino());
                }
            }
            git(&ours, &["fsck", "--full", "--strict"])?;
            run(&ours, &["fsck", "--full"])?;

            let url = file_url(&source)?;
            run(root, &["clone", "--no-checkout", &format, &url, "url-copy"])?;
            let pack_hash = fs::read_dir(&source_pack)?
                .collect::<std::io::Result<Vec<_>>>()?
                .into_iter()
                .map(|entry| entry.file_name())
                .find(|name| Path::new(name).extension().is_some_and(|ext| ext == "pack"))
                .ok_or("source pack")?;
            assert!(
                root.join("url-copy/.git/objects/pack")
                    .join(pack_hash)
                    .is_file()
            );

            // Each interruption leaves the destination unpublished and the
            // original source available for a fresh clone.
            #[cfg(debug_assertions)]
            for point in [
                "transport.pack-validated",
                "transport.pack-before-index",
                "transport.clone-before-publish",
            ] {
                use std::process::Command;
                let output = Command::new(env!("CARGO_BIN_EXE_rgit"))
                    .arg("-C")
                    .arg(root)
                    .args(["clone", "--no-checkout", &format, "./packed", "retry"])
                    .env("RGIT_FAILPOINT", format!("{point}:abort"))
                    .output()?;
                lifecycle_support::crash::expect_abort(&output, point)?;
                assert!(!root.join("retry").exists());
                git(&source, &["fsck", "--full", "--strict"])?;
            }
            #[cfg(debug_assertions)]
            run(
                root,
                &["clone", "--no-checkout", &format, "./packed", "retry"],
            )?;

            // file:// transfers only the selected closure, even when the
            // source stores more than that closure in its one pack.
            fs::write(source.join("other-object"), b"not a clone ref target")?;
            let extra =
                String::from_utf8(git(&source, &["hash-object", "-w", "other-object"])?.stdout)?;
            let extra = extra.trim_end();
            git(&source, &["update-ref", "refs/custom/object", extra])?;
            git(&source, &["repack", "-ad"])?;
            run(
                root,
                &["clone", "--no-checkout", &format, &url, "url-selected"],
            )?;
            git(
                root,
                &["clone", "--no-checkout", &format, &url, "git-url-selected"],
            )?;
            for name in ["url-selected", "git-url-selected"] {
                assert!(
                    !git_command(&root.join(name))
                        .args(["cat-file", "-e", extra])
                        .output()?
                        .status
                        .success(),
                    "{name} copied an object outside the selected closure"
                );
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_packed_clone_refuses_live_and_final_unmapped_corruption() -> Result {
    use std::{os::unix::fs::PermissionsExt, process::Command};

    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for hash in ["sha1", "sha256"] {
        for phase in ["live", "final-unmap"] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            init(root, "source", hash, "files", false)?;
            let source = root.join("source");
            commit(&source, "before mapping")?;
            git(&source, &["repack", "-ad"])?;
            // The control must retain an independent pack inode while the
            // source is deliberately overwritten through a shared mapping.
            run(
                root,
                &[
                    "clone",
                    "--no-checkout",
                    "--no-hardlinks",
                    "./source",
                    "control",
                ],
            )?;
            let pack = fs::read_dir(source.join(".git/objects/pack"))?
                .collect::<std::io::Result<Vec<_>>>()?
                .into_iter()
                .map(|entry| entry.path())
                .find(|path| path.extension().is_some_and(|ext| ext == "pack"))
                .ok_or("fixture pack")?;
            let mapped = root.join("mapped");
            fs::hard_link(&pack, &mapped)?;
            fs::set_permissions(&mapped, fs::Permissions::from_mode(0o600))?;
            let child = Command::new("python3")
                .args(["-I"])
                .arg(&helper)
                .arg(root)
                .args([phase, "::command::", env!("CARGO_BIN_EXE_rgit"), "-C"])
                .arg(root)
                .args(["clone", "--no-checkout", "./source", "damaged"])
                .output()?;
            assert!(child.status.success(), "{child:?}");
            let evidence = String::from_utf8(child.stdout)?;
            if evidence.contains("STATUS SKIP") {
                eprintln!("{evidence}");
                continue;
            }
            eprintln!("{evidence}");
            assert!(
                evidence.contains("STATUS PASS") && evidence.contains("RESULT 128 "),
                "{evidence}"
            );
            assert!(!root.join("damaged").exists());
            git(&root.join("control"), &["fsck", "--full", "--strict"])?;
        }
    }
    Ok(())
}

// upstream=t5537
#[test]
fn local_shallow_transport_matches_c_git() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            init(root, "source space", hash, backend, false)?;
            let source = root.join("source space");
            for revision in ["a", "b", "c", "d"] {
                commit(&source, revision)?;
            }
            git(&source, &["branch", "other", "HEAD~1"])?;
            git(&source, &["tag", "-am", "inside", "inside", "HEAD~1"])?;
            git(&source, &["tag", "-am", "outside", "outside", "HEAD~2"])?;
            let url = file_url(&source)?;
            let actual = root.join("actual");
            let cgit = root.join("oracle");
            run(root, &["clone", "--depth=2", &url, "actual"])?;
            git(
                root,
                &[
                    "clone",
                    "--depth=2",
                    "--ref-format",
                    backend,
                    &url,
                    "oracle",
                ],
            )?;
            assert_eq!(
                fs::read(actual.join(".git/shallow"))?,
                fs::read(cgit.join(".git/shallow"))?,
                "{hash}/{backend}"
            );
            assert_eq!(
                git(&actual, &["tag", "-l"])?.stdout,
                git(&cgit, &["tag", "-l"])?.stdout
            );
            let queries = [
                "rev-parse",
                "--show-object-format",
                "--is-shallow-repository",
                "--show-ref-format",
            ];
            for clone in [&actual, &cgit] {
                assert_eq!(run(clone, &queries)?.stdout, git(clone, &queries)?.stdout);
            }
            assert_eq!(
                run(&actual, &["rev-list", "--count", "HEAD"])?.stdout,
                b"2\n"
            );
            assert_eq!(
                run(&actual, &["log", "--oneline"])?
                    .stdout
                    .split(|&b| b == b'\n')
                    .count(),
                3
            );
            assert_eq!(
                fs::read(actual.join("mapped"))?,
                fs::read(cgit.join("mapped"))?
            );
            assert!(
                !git_command(&actual)
                    .args(["show-ref", "--verify", "refs/remotes/origin/other"])
                    .output()?
                    .status
                    .success()
            );
            run(&actual, &["commit-graph", "write", "--reachable"])?;
            assert!(!actual.join(".git/objects/info/commit-graph").exists());
            run(&actual, &["commit-graph", "verify"])?;
            run(&actual, &["repack", "-a", "-d"])?;
            run(&actual, &["gc"])?;
            run(&actual, &["fsck", "--strict"])?;
            git(&actual, &["fsck", "--strict"])?;
            run(&actual, &["fetch", "--depth=3"])?;
            assert_eq!(
                git(&actual, &["rev-list", "--count", "HEAD"])?.stdout,
                b"3\n"
            );
            // Let Git finish any repack before the next fetch and fsck.
            // Detached maintenance can remove loose objects mid-scan.
            git(
                &actual,
                &[
                    "-c",
                    "maintenance.autoDetach=false",
                    "-c",
                    "gc.autoDetach=false",
                    "fetch",
                    "--unshallow",
                ],
            )?;
            run(&actual, &["fetch", "--tags"])?;
            run(&cgit, &["fetch", "--unshallow"])?;
            assert_eq!(
                run(&cgit, &["rev-parse", "--is-shallow-repository"])?.stdout,
                b"false\n"
            );
            for clone in [&actual, &cgit] {
                assert!(!clone.join(".git/shallow").exists());
                git(clone, &["fsck", "--strict"])?;
                assert_eq!(git(clone, &["rev-list", "--count", "HEAD"])?.stdout, b"4\n");
            }
            run(
                root,
                &[
                    "clone",
                    "--single-branch",
                    "-b",
                    "other",
                    "./source space",
                    "other",
                ],
            )?;
            assert_eq!(
                ref_id(&root.join("other"), "HEAD")?,
                ref_id(&source, "other")?
            );
            run(
                root,
                &[
                    "clone",
                    "--no-checkout",
                    "-b",
                    "inside",
                    "./source space",
                    "tag",
                ],
            )?;
            assert_eq!(
                ref_id(&root.join("tag"), "HEAD")?,
                ref_id(&source, "inside^{commit}")?
            );
            assert!(!root.join("tag/mapped").exists());
            run(root, &["clone", "--bare", "./source space", "snapshot.git"])?;
            git(&root.join("snapshot.git"), &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn local_update_prune_push_and_lease_match_c_git() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let root = tempfile::tempdir()?;
            init(root.path(), "server.git", hash, backend, true)?;
            let server = root.path().join("server.git");
            init(root.path(), "client", hash, backend, false)?;
            let client = root.path().join("client");
            git(&client, &["config", "user.name", "Test"])?;
            git(&client, &["config", "user.email", "test@example.invalid"])?;
            commit(&client, "a")?;
            let a = ref_id(&client, "main")?;
            commit(&client, "b")?;
            let b = ref_id(&client, "main")?;
            git(&client, &["remote", "add", "origin", "../server.git"])?;
            run(&client, &["push"])?;
            assert_eq!(ref_id(&server, "main")?, b);
            run(&client, &["push", "origin", "main:topic"])?;
            git(&server, &["update-ref", "refs/heads/topic", &a])?;
            let stale = rgit(
                &client,
                &["push", "--force-with-lease", "origin", "main:topic"],
            )?;
            assert_eq!(stale.status.code(), Some(1));
            assert_eq!(ref_id(&server, "topic")?, a);
            let absent = "--force-with-lease=refs/heads/topic:";
            assert_eq!(
                rgit(&client, &["push", absent, "origin", "main:topic"])?
                    .status
                    .code(),
                Some(1)
            );
            run(
                &client,
                &["push", &format!("{absent}{a}"), "origin", "main:topic"],
            )?;
            assert_eq!(ref_id(&server, "topic")?, b);
            assert_eq!(
                rgit(&client, &["push", "origin", "main~1:topic"])?
                    .status
                    .code(),
                Some(1)
            );
            run(&client, &["push", "--force", "origin", "main~1:topic"])?;
            git(
                &client,
                &["push", &format!("{absent}{a}"), "origin", "main:topic"],
            )?;
            assert_eq!(ref_id(&server, "topic")?, b);
            git(&server, &["pack-refs", "--all"])?;
            run(&client, &["push", "--delete", "origin", "topic"])?;
            assert!(
                !git_command(&server)
                    .args(["rev-parse", "--verify", "topic"])
                    .output()?
                    .status
                    .success()
            );
            assert!(
                !git_command(&client)
                    .args(["rev-parse", "--verify", "origin/topic"])
                    .output()?
                    .status
                    .success()
            );
            git(&client, &["tag", "-am", "annotated", "tag"])?;
            run(&client, &["push", "--tags"])?;
            assert_eq!(ref_id(&server, "tag")?, ref_id(&client, "tag")?);
            git(&server, &["tag", "-am", "receiver-only", "receiver-only"])?;
            let remote_tag = ref_id(&server, "refs/tags/receiver-only")?;
            assert_eq!(
                rgit(
                    &client,
                    &[
                        "push",
                        "--delete",
                        "--force-with-lease=receiver-only:",
                        "origin",
                        "receiver-only",
                    ]
                )?
                .status
                .code(),
                Some(1)
            );
            run(
                &client,
                &[
                    "push",
                    "--delete",
                    &format!("--force-with-lease=receiver-only:{remote_tag}"),
                    "origin",
                    "receiver-only",
                ],
            )?;
            assert!(
                !git_command(&server)
                    .args(["rev-parse", "--verify", "refs/tags/receiver-only"])
                    .output()?
                    .status
                    .success()
            );
            git(&server, &["branch", "stale"])?;
            run(&client, &["remote", "update"])?;
            assert_eq!(ref_id(&client, "origin/stale")?, b);
            git(&server, &["branch", "-D", "stale"])?;
            run(&client, &["remote", "prune", "origin"])?;
            assert!(
                !git_command(&client)
                    .args(["rev-parse", "--verify", "origin/stale"])
                    .output()?
                    .status
                    .success()
            );
            git(&server, &["branch", "stale"])?;
            run(&client, &["fetch"])?;
            git(&server, &["branch", "-D", "stale"])?;
            run(&client, &["fetch", "--prune"])?;
            assert!(
                !git_command(&client)
                    .args(["rev-parse", "--verify", "origin/stale"])
                    .output()?
                    .status
                    .success()
            );
            git(&client, &["update-ref", "refs/heads/main", &a])?;
            git(&client, &["reset", "--hard", "HEAD"])?;
            run(&client, &["pull", "--ff-only", "../server.git", "main"])?;
            assert_eq!(ref_id(&client, "main")?, b);
            let listed = run(&client, &["ls-remote", "../server.git"])?;
            assert_eq!(
                listed.stdout,
                git(&client, &["ls-remote", "../server.git"])?.stdout
            );
            git(&server, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn local_endpoint_policy_refuses_helpers_hooks_and_ancestor_discovery() -> Result {
    let source = support::fixture("sha1")?;
    let root = source.path();
    fs::create_dir(root.join("nested"))?;
    let url = file_url(root)?;
    for endpoint in [
        "ext::echo",
        "fd::1",
        "file://remote/tmp/a",
        "file:///tmp/%00",
        "./nested",
    ] {
        let clone = root.join("rejected");
        assert!(
            !rgit(root, &["clone", endpoint, "rejected"])?
                .status
                .success(),
            "{endpoint}"
        );
        assert!(!clone.exists(), "{endpoint}");
    }
    git(root, &["config", "core.hooksPath", "../outside"])?;
    assert!(!rgit(root, &["clone", &url, "rejected"])?.status.success());
    assert!(!root.join("rejected").exists());
    git(root, &["config", "--unset", "core.hooksPath"])?;
    git(root, &["config", "filter.x.smudge", "false"])?;
    run(root, &["clone", &url, "inert-filter"])?;
    git(root, &["config", "--unset", "filter.x.smudge"])?;
    init(root, "receiver.git", "sha1", "files", true)?;
    let receiver = root.join("receiver.git");
    fs::write(receiver.join("hooks/pre-receive"), b"exit 99\n")?;
    assert!(
        !rgit(root, &["push", "./receiver.git", "main"])?
            .status
            .success()
    );
    assert_eq!(fs::read_dir(receiver.join("objects/pack"))?.count(), 0);
    assert!(!receiver.join("refs/heads/main").exists());
    Ok(())
}

#[cfg(debug_assertions)]
#[allow(unused_imports)]
use crate::lifecycle_support;

#[cfg(debug_assertions)]
#[test]
fn local_transfer_crashes_preserve_connectivity_and_retry() -> Result {
    use lifecycle_support::crash::{expect_abort, with_failpoint};
    use std::process::Command;

    fn clean_owned(directory: &Path) -> Result {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(".rgit-quarantine-") {
                fs::remove_dir_all(entry.path())?;
            } else if entry.file_type()?.is_dir() {
                clean_owned(&entry.path())?;
            } else if name.ends_with(".lock") {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    for (hash, backend) in [("sha1", "files"), ("sha256", "reftable")] {
        let root = tempfile::tempdir()?;
        let source = root.path().join("source");
        init(root.path(), "source", hash, backend, false)?;
        for revision in ["a", "b", "c", "d"] {
            commit(&source, revision)?;
        }
        for point in [
            "transport.pack-before-index",
            "transport.shallow-after-additions",
            "transport.shallow-after-index",
            "transport.fetch-before-refs",
        ] {
            let local = root.path().join("fetch");
            init(root.path(), "fetch", hash, backend, false)?;
            git(&local, &["remote", "add", "origin", "../source"])?;
            let mut child = Command::new(env!("CARGO_BIN_EXE_rgit"));
            child.arg("-C").arg(&local).args(["fetch", "--depth=1"]);
            with_failpoint(&mut child, point);
            expect_abort(&child.output()?, point)?;
            assert!(
                !git_command(&local)
                    .args(["rev-parse", "--verify", "origin/main"])
                    .output()?
                    .status
                    .success()
            );
            git(&local, &["fsck", "--strict"])?;
            clean_owned(&local.join(".git"))?;
            run(&local, &["fetch", "--depth=1"])?;
            assert_eq!(
                git(&local, &["rev-list", "--count", "origin/main"])?.stdout,
                b"1\n"
            );
            git(&local, &["fsck", "--strict"])?;
            fs::remove_dir_all(local)?;
        }
        let receiver = root.path().join("receiver.git");
        init(root.path(), "receiver.git", hash, backend, true)?;
        let mut child = Command::new(env!("CARGO_BIN_EXE_rgit"));
        child
            .arg("-C")
            .arg(&source)
            .args(["push", "../receiver.git", "main"]);
        for point in ["transport.pack-before-index", "transport.push-before-refs"] {
            with_failpoint(&mut child, point);
            expect_abort(&child.output()?, point)?;
            assert!(
                !git_command(&receiver)
                    .args(["rev-parse", "--verify", "main"])
                    .output()?
                    .status
                    .success()
            );
            git(&receiver, &["fsck", "--strict"])?;
            clean_owned(&receiver)?;
        }
        run(&source, &["push", "../receiver.git", "main"])?;
        assert_eq!(ref_id(&receiver, "main")?, ref_id(&source, "main")?);
        git(&receiver, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn local_push_lease_cas_rejects_a_concurrent_writer() -> Result {
    use lifecycle_support::crash::Paused;
    use std::process::Command;

    for backend in ["files", "reftable"] {
        let root = tempfile::tempdir()?;
        init(root.path(), "client", "sha256", backend, false)?;
        init(root.path(), "server.git", "sha256", backend, true)?;
        let client = root.path().join("client");
        let server = root.path().join("server.git");
        commit(&client, "a")?;
        let a = ref_id(&client, "main")?;
        commit(&client, "b")?;
        let b = ref_id(&client, "main")?;
        run(&client, &["push", "../server.git", "main:topic"])?;
        commit(&client, "c")?;
        let mut child = Command::new(env!("CARGO_BIN_EXE_rgit"));
        child.arg("-C").arg(&client).args([
            "push",
            &format!("--force-with-lease=refs/heads/topic:{b}"),
            "../server.git",
            "main:topic",
        ]);
        let paused = Paused::spawn(&mut child, "transport.pack-validated")?;
        git(&server, &["update-ref", "refs/heads/topic", &a, &b])?;
        let output = paused.release()?;
        assert!(!output.status.success());
        assert_eq!(ref_id(&server, "topic")?, a);
        let c = ref_id(&client, "main")?;
        assert!(
            !git_command(&server)
                .args(["cat-file", "-e", &c])
                .output()?
                .status
                .success()
        );
        git(&server, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_live_and_final_unmap_local_shallow_transfer() -> Result {
    use std::process::Command;

    for hash in ["sha1", "sha256"] {
        for phase in ["live", "final-unmap"] {
            let root = tempfile::tempdir()?;
            init(root.path(), "source", hash, "files", false)?;
            init(root.path(), "receiver.git", hash, "reftable", true)?;
            let source = root.path().join("source");
            let local = root.path().join("clone");
            let receiver = root.path().join("receiver.git");
            for revision in ["a", "b", "c"] {
                commit(&source, revision)?;
            }
            run(&source, &["push", "../receiver.git", "main"])?;
            run(root.path(), &["clone", "--depth=1", "./source", "clone"])?;
            let committed = fs::read(local.join("mapped"))?;
            let index = fs::read(local.join(".git/index"))?;
            let helper = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/lifecycle_support/apfs_write_gate.py");
            let mut command = Command::new("python3");
            command.args(["-I"]).arg(helper).arg(&local).arg(phase);
            for args in [
                &["fetch", "--depth=2"][..],
                &["push", "../receiver.git", "main:mapped-tip"][..],
            ] {
                command
                    .args(["::command::", env!("CARGO_BIN_EXE_rgit"), "-C"])
                    .arg(&local)
                    .args(args);
            }
            let output = command.output()?;
            let evidence = String::from_utf8(output.stdout)?;
            if evidence.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                eprintln!("{hash}: {evidence}");
                continue;
            }
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(evidence.contains("STATUS PASS"), "{evidence}");
            assert_eq!(evidence.matches("RESULT 0 ").count(), 2, "{evidence}");
            eprintln!("{hash} {phase}: {evidence}");
            assert_ne!(fs::read(local.join("mapped"))?, committed);
            assert_eq!(fs::read(local.join(".git/index"))?, index);
            assert_eq!(
                git(&local, &["rev-list", "--count", "HEAD"])?.stdout,
                b"2\n"
            );
            assert_eq!(
                git(&receiver, &["show", "mapped-tip:mapped"])?.stdout,
                committed
            );
            git(&local, &["fsck", "--strict"])?;
            git(&receiver, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn local_depth_uses_the_nearest_path_through_merge_parents() -> Result {
    let roots = tempfile::tempdir()?;
    let root = roots.path();
    init(root, "source", "sha1", "files", false)?;
    let source = root.join("source");
    let tree = String::from_utf8(git(&source, &["mktree"])?.stdout)?
        .trim()
        .to_owned();
    let parents: &[&[usize]] = &[&[], &[0], &[0], &[1], &[2, 3], &[4, 1]];
    let mut ids = Vec::<String>::new();
    for (index, row) in parents.iter().enumerate() {
        let message = format!("revision {index}");
        let mut args = vec!["commit-tree", &tree, "-m", &message];
        for &parent in *row {
            args.extend(["-p", &ids[parent]]);
        }
        ids.push(
            String::from_utf8(git(&source, &args)?.stdout)?
                .trim()
                .to_owned(),
        );
    }
    git(&source, &["update-ref", "refs/heads/main", &ids[5]])?;
    let url = file_url(&source)?;
    run(root, &["clone", "--depth=3", &url, "actual"])?;
    git(root, &["clone", "--depth=3", &url, "oracle"])?;
    let mut expected = [&ids[0], &ids[2], &ids[3]];
    expected.sort_unstable();
    let expected = expected
        .iter()
        .map(|id| format!("{id}\n"))
        .collect::<String>();
    for name in ["actual", "oracle"] {
        let repo = root.join(name);
        assert_eq!(
            fs::read_to_string(repo.join(".git/shallow"))?,
            expected,
            "{name}"
        );
        git(&repo, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn local_relative_date_and_excluded_shallow_requests_match_git() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            init(root, "source", hash, backend, false)?;
            let source = root.join("source");
            for (number, time) in [1_700_000_000, 1_710_000_000, 1_720_000_000, 1_730_000_000]
                .into_iter()
                .enumerate()
            {
                let date = format!("{time} +0000");
                let output = git_command(&source)
                    .args(["commit", "--allow-empty", "-m", &format!("commit {number}")])
                    .env("GIT_AUTHOR_DATE", &date)
                    .env("GIT_COMMITTER_DATE", &date)
                    .output()?;
                assert!(output.status.success(), "{output:?}");
            }
            git(&source, &["tag", "exclude", "HEAD~2"])?;
            let url = file_url(&source)?;
            let compare = |actual: &Path, oracle: &Path| -> Result {
                assert_eq!(
                    fs::read(actual.join(".git/shallow")).ok(),
                    fs::read(oracle.join(".git/shallow")).ok(),
                    "{hash}/{backend}"
                );
                assert_eq!(
                    run(actual, &["rev-list", "HEAD"])?.stdout,
                    git(oracle, &["rev-list", "HEAD"])?.stdout
                );
                git(actual, &["fsck", "--strict"])?;
                Ok(())
            };
            for (depth, label) in [
                ("--depth=1", "relative"),
                ("--shallow-since=2024-03-15T00:00:00Z", "since"),
                ("--shallow-exclude=exclude", "exclude"),
            ] {
                let oracle_name = format!("oracle-{label}");
                let actual = root.join(label);
                let oracle = root.join(&oracle_name);
                run(
                    root,
                    &[
                        "clone",
                        depth,
                        "--ref-format",
                        backend,
                        "--server-option",
                        "example=value",
                        &url,
                        label,
                    ],
                )?;
                git(
                    root,
                    &["clone", depth, "--ref-format", backend, &url, &oracle_name],
                )?;
                compare(&actual, &oracle)?;
                if label == "relative" {
                    run(&actual, &["fetch", "--deepen=2"])?;
                    git(&oracle, &["fetch", "--deepen=2"])?;
                    compare(&actual, &oracle)?;
                    run(&actual, &["fetch", "--unshallow"])?;
                    git(&oracle, &["fetch", "--unshallow"])?;
                    compare(&actual, &oracle)?;
                }
            }
        }
    }
    Ok(())
}

#[test]
fn fetching_from_shallow_source_requires_update_shallow_before_publication() -> Result {
    for (hash, backend) in [("sha1", "reftable"), ("sha256", "files")] {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        init(root, "source", hash, backend, false)?;
        let source = root.join("source");
        for revision in ["one", "two", "three"] {
            commit(&source, revision)?;
        }
        let url = file_url(&source)?;
        git(
            root,
            &[
                "clone",
                "--depth=1",
                "--ref-format",
                backend,
                &url,
                "shallow",
            ],
        )?;
        init(root, "target", hash, backend, false)?;
        let target = root.join("target");
        let shallow_url = file_url(&root.join("shallow"))?;
        git(&target, &["remote", "add", "origin", &shallow_url])?;
        let rejected = rgit(&target, &["fetch"])?;
        assert!(!rejected.status.success(), "{rejected:?}");
        assert!(!target.join(".git/shallow").exists());
        assert!(git(&target, &["for-each-ref"])?.stdout.is_empty());
        assert_eq!(fs::read_dir(target.join(".git/objects/pack"))?.count(), 0);
        run(&target, &["fetch", "--update-shallow"])?;
        assert_eq!(
            git(&target, &["rev-list", "--count", "origin/main"])?.stdout,
            b"1\n"
        );
        git(&target, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn orca_bulk_fetch_prepares_loose_shadows_before_atomic_publication() -> Result {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    init(root, "src", "sha1", "files", false)?;
    let src = root.join("src");
    commit(&src, "base")?;
    git(root, &["clone", "src", "dst"])?;
    let dst = root.join("dst");
    let old = ref_id(&dst, "HEAD")?;
    commit(&src, "next")?;
    let new = ref_id(&src, "HEAD")?;
    for i in 0..40 {
        git(
            &src,
            &["update-ref", &format!("refs/heads/topic-{i}"), &new],
        )?;
        git(
            &dst,
            &[
                "update-ref",
                &format!("refs/remotes/origin/topic-{i}"),
                &old,
            ],
        )?;
    }
    let names = ["for-each-ref", "--format=%(objectname) %(refname)"];
    let before = git(&dst, &names)?.stdout;
    let lock = dst.join(".git/refs/remotes/origin/topic-9.lock");
    fs::write(&lock, b"another writer")?;
    assert!(!rgit(&dst, &["fetch", "origin"])?.status.success());
    assert_eq!(fs::read(&lock)?, b"another writer");
    fs::remove_file(lock)?;
    assert_eq!(git(&dst, &names)?.stdout, before);
    #[cfg(debug_assertions)]
    for phase in ["transport.atomic-packed-prepared", "transport.ref-logged"] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
            .arg("-C")
            .arg(&dst)
            .args(["fetch", "origin"])
            .env("RGIT_FAILPOINT", format!("{phase}:error"))
            .output()?;
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(phase),
            "{output:?}"
        );
        assert_eq!(git(&dst, &names)?.stdout, before);
    }
    run(&dst, &["fetch", "origin"])?;
    let refs = git(&dst, &names)?.stdout;
    for i in 0..40 {
        let name = format!("refs/remotes/origin/topic-{i}");
        assert!(String::from_utf8_lossy(&refs).contains(&format!("{new} {name}\n")));
        assert!(!dst.join(".git").join(&name).exists());
        let log = fs::read_to_string(dst.join(".git/logs").join(name))?;
        assert!(
            log.lines()
                .last()
                .is_some_and(|s| s.starts_with(&format!("{old} {new} ")))
        );
    }
    git(&dst, &["fsck", "--strict"])?;
    Ok(())
}

#[test]
fn orca_packed_listing_uses_loose_overrides_and_name_only_formats() -> Result {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    init(root, "src", "sha1", "files", false)?;
    let src = root.join("src");
    commit(&src, "first")?;
    let old = ref_id(&src, "HEAD")?;
    commit(&src, "second")?;
    let mut packed = String::from("# pack-refs with: sorted\n");
    for i in 0..1000 {
        packed.push_str(&format!("{old} refs/heads/topic-{i:04}\n"));
    }
    fs::write(src.join(".git/packed-refs"), packed)?;
    git(&src, &["update-ref", "refs/heads/topic-0100", "HEAD"])?;
    git(
        &src,
        &["symbolic-ref", "refs/heads/topic-0300", "refs/heads/main"],
    )?;
    support::same(&src, &["for-each-ref"])?;
    fs::remove_file(src.join(".git/objects").join(&old[..2]).join(&old[2..]))?;
    support::same(
        &src,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname) %(symref)",
        ],
    )?;
    Ok(())
}
