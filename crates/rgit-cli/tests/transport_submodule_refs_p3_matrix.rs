//! PWR-714. Independent black-box scenarios keyed by coverage area.
use crate::support::{Result, fixture, git, git_command};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn invoke(root: &Path, native: bool, args: &[&str]) -> Result<Output> {
    let mut command = if native {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
        cmd.current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global"))
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid");
        cmd
    } else {
        git_command(root)
    };
    Ok(command
        .env("PAGER", "cat")
        .env("GIT_PAGER", "cat")
        .args(args)
        .output()?)
}

fn run(root: &Path, native: bool, args: &[&str]) -> Result<Vec<u8>> {
    let output = invoke(root, native, args)?;
    assert!(
        output.status.success(),
        "native={native} {args:?}: {output:?}"
    );
    Ok(output.stdout)
}

fn same(root: &Path, args: &[&str]) -> Result {
    let expected = run(root, false, args)?;
    let actual = run(root, true, args)?;
    assert_eq!(actual, expected, "{args:?}");
    Ok(())
}

fn refs(root: &Path) -> Result<Vec<u8>> {
    Ok(git(
        root,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname) %(symref)",
        ],
    )?
    .stdout)
}

fn fetch_state(root: &Path) -> Result<(Vec<u8>, String)> {
    Ok((
        refs(root)?,
        fs::read_to_string(root.join(".git/FETCH_HEAD"))?.replace('\\', "/"),
    ))
}

const CLIENTS: [(&str, bool); 2] = [("git-client", false), ("native-client", true)];

// upstream=t5503
// upstream=t5513
// upstream=t5515
#[test]
fn tracking_merges_and_tag_following() -> Result {
    for (hash, backend) in [("sha1", "files"), ("sha256", "reftable")] {
        let source = fixture(hash)?;
        let root = source.path();
        git(root, &["commit", "--allow-empty", "-m", "next"])?;
        git(root, &["tag", "tip"])?;
        git(root, &["switch", "-c", "side", "other"])?;
        git(root, &["commit", "--allow-empty", "-m", "unrelated tip"])?;
        git(root, &["tag", "-a", "side-tag", "-m", "unrelated"])?;
        git(root, &["switch", "main"])?;
        for (name, _) in CLIENTS {
            git(
                root,
                &[
                    "init",
                    "-b",
                    "main",
                    "--object-format",
                    hash,
                    "--ref-format",
                    backend,
                    name,
                ],
            )?;
            let dir = root.join(name);
            git(&dir, &["remote", "add", "origin", ".."])?;
            git(&dir, &["config", "remote.origin.followRemoteHEAD", "never"])?;
        }
        let check = |specs: &[&str]| -> Result {
            let mut args = vec!["fetch", "origin"];
            args.extend_from_slice(specs);
            for (name, native) in CLIENTS {
                run(&root.join(name), native, &args)?;
            }
            assert_eq!(
                fetch_state(&root.join("native-client"))?,
                fetch_state(&root.join("git-client"))?,
                "{args:?}"
            );
            Ok(())
        };
        let configure = |key: &str, value: &str| -> Result {
            for (name, _) in CLIENTS {
                git(&root.join(name), &["config", "--replace-all", key, value])?;
            }
            Ok(())
        };
        check(&["main"])?;
        check(&["main:refs/remotes/copy/main"])?;
        check(&["main", "other"])?;
        configure(
            "remote.origin.fetch",
            "+refs/heads/other:refs/remotes/origin/other",
        )?;
        check(&[])?;
        configure("branch.main.remote", "origin")?;
        configure("branch.main.merge", "refs/heads/main")?;
        check(&[])?;
        git(root, &["tag", "-a", "late", "-m", "after fetch"])?;
        check(&[])?;
        for (name, _) in CLIENTS {
            git(
                &root.join(name),
                &["config", "--add", "remote.origin.fetch", "^refs/heads/main"],
            )?;
        }
        check(&[])?;
    }
    Ok(())
}

// upstream=t5535
// upstream=t5565
#[test]
fn symbolic_sources_and_multiple_push_urls() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    git(
        root,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
    )?;
    same(root, &["ls-remote", "--symref", ".", "refs/heads/alias"])?;
    same(root, &["branch", "--color=always"])?;
    let mut reports = Vec::new();
    for (name, native) in CLIENTS {
        git(root, &["init", "-b", "unborn", name])?;
        let client = root.join(name);
        git(&client, &["remote", "add", "origin", ".."])?;
        git(
            &client,
            &["config", "remote.origin.followRemoteHEAD", "never"],
        )?;
        run(
            &client,
            native,
            &["fetch", "origin", "alias:refs/heads/main"],
        )?;
        git(&client, &["symbolic-ref", "HEAD", "refs/heads/main"])?;
        for target in ["one.git", "two.git"] {
            git(&client, &["init", "--bare", "-b", "main", target])?;
            git(
                &client,
                &["config", "--add", "remote.origin.pushurl", target],
            )?;
        }
        reports.push(run(
            &client,
            native,
            &["push", "--porcelain", "origin", "HEAD:refs/heads/topic"],
        )?);
    }
    assert_eq!(reports[0], reports[1]);
    for path in ["", "one.git", "two.git"] {
        let expected = refs(&root.join("git-client").join(path))?;
        assert!(!expected.is_empty());
        assert_eq!(refs(&root.join("native-client").join(path))?, expected);
    }
    let client = root.join("native-client");
    git(
        &client,
        &["config", "--add", "remote.origin.pushurl", "ext::forbidden"],
    )?;
    let failed = invoke(
        &client,
        true,
        &["push", "origin", "main:refs/heads/blocked"],
    )?;
    assert!(!failed.status.success());
    for target in ["one.git", "two.git"] {
        assert_eq!(
            refs(&client.join(target))?,
            refs(&root.join("git-client").join(target))?
        );
    }
    Ok(())
}

// upstream=t5561
// upstream=t5802
// upstream=t0611
#[test]
fn reftable_http_and_execution_boundaries() -> Result {
    let source = fixture("sha256")?;
    let root = source.path();
    git(
        root,
        &[
            "clone",
            "--ref-format=reftable",
            "--bare",
            ".",
            "server.git",
        ],
    )?;
    let server = crate::transport_http::Server::start(root, None, false)?;
    for (name, native) in CLIENTS {
        git(
            root,
            &[
                "init",
                "-b",
                "main",
                "--object-format=sha256",
                "--ref-format=reftable",
                name,
            ],
        )?;
        let client = root.join(name);
        run(
            &client,
            native,
            &["fetch", &server.url, "refs/heads/main:refs/remotes/up/main"],
        )?;
        git(&client, &["fsck", "--strict"])?;
    }
    server.finish();
    assert_eq!(
        fetch_state(&root.join("native-client"))?,
        fetch_state(&root.join("git-client"))?
    );
    let cgi = invoke(root, true, &["http-backend"])?;
    assert!(!cgi.status.success() && cgi.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&cgi.stderr)
            .contains("external HTTP transport commands are unsupported"),
        "{cgi:?}"
    );
    for url in ["ext::unused", "unavailable-helper::repo"] {
        let args = ["ls-remote", url];
        assert!(
            !git_command(root)
                .args(["-c", "protocol.allow=never"])
                .args(args)
                .output()?
                .status
                .success()
        );
        let refusal = invoke(root, true, &args)?;
        assert!(!refusal.status.success() && refusal.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&refusal.stderr).contains("RemoteHelper"),
            "{refusal:?}"
        );
    }
    Ok(())
}

fn oid(root: &Path, rev: &str) -> Result<String> {
    Ok(String::from_utf8(git(root, &["rev-parse", rev])?.stdout)?
        .trim()
        .to_owned())
}

// upstream=t2206
// upstream=t7421
#[test]
fn ignored_modules_and_new_summary() -> Result {
    for hash in ["sha1", "sha256"] {
        let child = fixture(hash)?;
        git(
            child.path(),
            &["commit", "--allow-empty", "-m", "latest child"],
        )?;
        let parent = fixture(hash)?;
        let root = parent.path();
        fs::write(root.join(".gitignore"), b"vendor\n")?;
        let url = child
            .path()
            .to_str()
            .ok_or("child path")?
            .replace('\\', "/");
        let add = [
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            &url,
            "vendor",
        ];
        let before = git(root, &["ls-files", "-s"])?.stdout;
        for native in [false, true] {
            let out = invoke(root, native, &add)?;
            assert!(!out.status.success(), "{out:?}");
            assert!(!root.join("vendor").exists());
            assert!(!root.join(".gitmodules").exists());
            assert_eq!(git(root, &["ls-files", "-s"])?.stdout, before);
        }
        run(
            root,
            true,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "--force",
                &url,
                "vendor",
            ],
        )?;
        assert_eq!(oid(root, ":vendor")?, oid(child.path(), "HEAD")?);
        same(root, &["submodule", "summary", "--cached"])?;
        same(root, &["submodule", "summary", "HEAD", "--", "vendor"])?;
        git(root, &["commit", "-m", "record pin"])?;
        git(&root.join("vendor"), &["checkout", "HEAD^"])?;
        git(root, &["config", "submodule.vendor.ignore", "all"])?;
        git(root, &["add", "vendor"])?;
        let expected = git(root, &["ls-files", "--stage", "vendor"])?.stdout;
        git(root, &["reset", "HEAD", "--", "vendor"])?;
        run(root, true, &["add", "vendor"])?;
        assert_eq!(
            git(root, &["ls-files", "--stage", "vendor"])?.stdout,
            expected
        );
        assert_eq!(oid(root, ":vendor")?, oid(child.path(), "HEAD^")?);
    }
    Ok(())
}

// upstream=t3050
// upstream=t4059
// upstream=t4134
// upstream=t6008
#[test]
fn uninitialized_gitlinks_are_not_parent_objects() -> Result {
    for hash in ["sha1", "sha256"] {
        let child = fixture(hash)?;
        git(
            child.path(),
            &["commit", "--allow-empty", "-m", "initial child pin"],
        )?;
        let first = oid(child.path(), "HEAD")?;
        git(
            child.path(),
            &["commit", "--allow-empty", "-m", "child only"],
        )?;
        let second = oid(child.path(), "HEAD")?;
        let source = fixture(hash)?;
        let root = source.path();
        for pin in [&first, &second] {
            git(
                root,
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("160000,{pin},lib"),
                ],
            )?;
            git(root, &["commit", "-m", "move pin"])?;
        }
        fs::write(
            root.join("pin.patch"),
            git(root, &["diff", "HEAD^", "HEAD", "--", "lib"])?.stdout,
        )?;
        for (name, native) in CLIENTS {
            git(root, &["init", "-b", "main", "--object-format", hash, name])?;
            let dir = root.join(name);
            run(
                &dir,
                native,
                &[
                    "fetch",
                    "--no-recurse-submodules",
                    "..",
                    "main:refs/remotes/up/main",
                ],
            )?;
            git(&dir, &["reset", "--hard", "up/main^"])?;
            same(&dir, &["diff", "--submodule=short", "--", "lib"])?;
            same(&dir, &["rev-list", "--objects", "up/main", "--", "lib"])?;
            run(&dir, native, &["apply", "--index", "../pin.patch"])?;
            assert_eq!(oid(&dir, ":lib")?, second);
            assert!(
                !git_command(&dir)
                    .args(["cat-file", "-e", &second])
                    .status()?
                    .success()
            );
            same(&dir, &["diff", "--cached", "--", "lib"])?;
            git(&dir, &["fsck", "--strict"])?;
        }
        assert_eq!(
            fetch_state(&root.join("native-client"))?,
            fetch_state(&root.join("git-client"))?
        );
    }
    Ok(())
}

// upstream=t0612
// upstream=t1412
#[test]
fn jgit_table_and_reflog_cycles() -> Result {
    let repo = fixture("sha1")?;
    let root = repo.path();
    git(root, &["refs", "migrate", "--ref-format=reftable"])?;
    fs::write(root.join("empty"), [])?;
    git(root, &["hash-object", "-w", "empty"])?;
    // JGit 7.2 ReftableWriter, min=max=10, one PeeledNonTag ref to
    // the SHA-1 empty blob. Keep the independent writer bytes verbatim.
    let dir = root.join(".git/reftable");
    let name = "0x00000000000a-0x00000000000a-deadbeef.ref";
    fs::write(
        dir.join(name),
        include_bytes!("transport_fixtures/jgit-empty-blob.ref"),
    )?;
    let list = dir.join("tables.list");
    let mut tables = fs::read_to_string(&list)?;
    tables.push_str(&format!("{name}\n"));
    fs::write(list, tables)?;
    same(root, &["show-ref", "--verify", "refs/tags/interop"])?;
    run(root, true, &["update-ref", "refs/heads/jgit-check", "HEAD"])?;
    git(root, &["refs", "verify"])?;
    same(root, &["show-ref"])?;
    for hash in ["sha1", "sha256"] {
        let repo = fixture(hash)?;
        let root = repo.path();
        git(root, &["commit", "--allow-empty", "-m", "second"])?;
        let tip = oid(root, "HEAD")?;
        for rev in ["other", &tip, "other", &tip] {
            git(root, &["reset", "--soft", rev])?;
        }
        same(root, &["log", "-g", "--format=%H %gD", "HEAD"])?;
        git(
            root,
            &["symbolic-ref", "refs/heads/loop-a", "refs/heads/loop-b"],
        )?;
        git(
            root,
            &["symbolic-ref", "refs/heads/loop-b", "refs/heads/loop-a"],
        )?;
        for native in [false, true] {
            let out = invoke(root, native, &["reflog", "show", "loop-a"])?;
            assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
        }
    }
    Ok(())
}

// upstream=t3205
#[test]
fn branch_color_slots() -> Result {
    let repo = fixture("sha1")?;
    let root = repo.path();
    git(root, &["remote", "add", "up", "."])?;
    git(root, &["update-ref", "refs/remotes/up/main", "HEAD"])?;
    git(root, &["branch", "--set-upstream-to=up/main", "main"])?;
    for (key, value) in [
        ("current", "bold yellow"),
        ("local", "cyan"),
        ("remote", "magenta"),
        ("upstream", "red"),
    ] {
        git(root, &["config", &format!("color.branch.{key}"), value])?;
    }
    for args in [
        &["branch", "-a", "--color=always"][..],
        &["branch", "-vv", "--color=always"],
        &["branch", "-a", "--sort=-refname", "--color=always"],
        &["branch", "-a", "--no-color"],
        &["-c", "color.branch.local=blue", "branch", "--color"],
    ] {
        same(root, args)?;
    }
    Ok(())
}

// upstream=t3307
// upstream=t1420
#[test]
fn notes_blob_reuse_and_lost_found() -> Result {
    for hash in ["sha1", "sha256"] {
        let base = fixture(hash)?;
        let root = base.path();
        let mut control = None;
        for (name, native) in CLIENTS {
            git(root, &["clone", ".", name])?;
            let dir = root.join(name);
            git(&dir, &["commit", "--allow-empty", "-m", "target"])?;
            for args in [
                &["notes", "--ref=review", "add", "-m", "first", "HEAD^"][..],
                &["notes", "--ref=review", "append", "-m", "second", "HEAD^"],
                &["notes", "--ref=review", "copy", "HEAD^", "HEAD"],
            ] {
                run(&dir, native, args)?;
            }
            let notes = run(&dir, native, &["notes", "--ref=review", "list"])?;
            let body = run(&dir, native, &["notes", "--ref=review", "show", "HEAD"])?;
            assert_eq!(body, b"first\n\nsecond\n");
            git(&dir, &["commit", "--allow-empty", "-m", "recover me"])?;
            let commit = oid(&dir, "HEAD")?;
            git(&dir, &["reset", "--hard", "HEAD^"])?;
            let data = b"lost\0binary\xff\n";
            fs::write(dir.join("orphan"), data)?;
            let blob = String::from_utf8(git(&dir, &["hash-object", "-w", "orphan"])?.stdout)?;
            run(&dir, native, &["fsck", "--lost-found"])?;
            let lost = dir.join(".git/lost-found");
            let bytes = fs::read(lost.join("other").join(blob.trim()))?;
            assert_eq!(bytes, data);
            let recovered = fs::read(lost.join("commit").join(commit))?;
            if let Some(expected) = control.take() {
                assert_eq!((notes, recovered), expected);
            } else {
                control = Some((notes, recovered));
            }
        }
    }
    Ok(())
}
