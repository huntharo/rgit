//! Independent packet peers and C Git output oracles for PWR-604.
use crate::support::{Result, fixture, git, git_command, rgit};
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::Path,
    process::{Command, Output, Stdio},
    thread,
    time::Duration,
};

fn packet(line: &str) -> Vec<u8> {
    format!("{:04x}{line}", line.len() + 4).into_bytes()
}

fn upload(root: &Path, ours: bool, input: Option<&[u8]>) -> Result<Output> {
    let mut cmd = if ours {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
        cmd.current_dir(root)
            .env_remove("GIT_CONFIG_COUNT")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("absent"));
        cmd
    } else {
        git_command(root)
    };
    cmd.env("GIT_PROTOCOL", "version=2")
        .args(["upload-pack", "--stateless-rpc"]);
    if input.is_none() {
        cmd.arg("--advertise-refs");
    }
    let mut child = cmd
        .arg(".")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(request) = input {
        child
            .stdin
            .take()
            .ok_or("missing pipe")?
            .write_all(request)?;
    }
    Ok(child.wait_with_output()?)
}

fn success(out: Output) -> Vec<u8> {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn fetch_request(refs: &[&str], hash: &str) -> Vec<u8> {
    let mut bytes = packet("command=fetch\n");
    bytes.extend(packet(&format!("object-format={hash}\n")));
    bytes.extend(b"0001");
    bytes.extend(packet("no-progress\n"));
    for name in refs {
        bytes.extend(packet(&format!("want-ref {name}\n")));
    }
    bytes.extend(packet("done\n"));
    bytes.extend(b"0000");
    bytes
}

// upstream=t5703
#[test]
fn wanted_refs_precede_the_pack_for_both_hashes() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = fixture(hash)?;
        let root = dir.path();
        git(root, &["config", "uploadpack.allowRefInWant", "true"])?;
        git(root, &["config", "uploadpack.allowFilter", "true"])?;
        let advert = String::from_utf8(success(upload(root, true, None)?))?;
        assert!(advert.contains("fetch=shallow wait-for-done filter ref-in-want\n"));
        let input = fetch_request(&["refs/tags/v1", "refs/heads/main", "HEAD"], hash);
        let expected = success(upload(root, false, Some(&input))?);
        let ours = success(upload(root, true, Some(&input))?);
        let end = expected
            .windows(9)
            .position(|w| w == b"packfile\n")
            .ok_or("no packfile")?
            + 9;
        assert_eq!(ours.get(..end), Some(&expected[..end]));
        assert_eq!(ours.get(end + 4..end + 9), Some(b"\x01PACK".as_slice()));
    }
    Ok(())
}

// upstream=t5703
#[test]
fn invalid_wants_never_emit_partial_results() -> Result {
    let dir = fixture("sha1")?;
    let root = dir.path();
    assert!(!String::from_utf8(success(upload(root, true, None)?))?.contains("ref-in-want"));
    for (enabled, name, reason) in [
        (false, "HEAD", "disabled"),
        (true, "refs/heads/missing", "unknown ref"),
        (true, "refs/heads/main", "duplicate want-ref"),
    ] {
        if enabled {
            git(root, &["config", "uploadpack.allowRefInWant", "true"])?;
        }
        let request = fetch_request(&["refs/heads/main", name], "sha1");
        let out = upload(root, true, Some(&request))?;
        assert!(!out.status.success());
        let message = String::from_utf8(out.stdout)?;
        assert!(
            message[4..].starts_with("ERR ") && message.contains(reason),
            "{message}"
        );
        assert!(!message.contains("wanted-refs") && !message.contains("packfile"));
    }
    Ok(())
}

// upstream=t5703
#[test]
fn named_fetch_interoperates_with_git() -> Result {
    rgit_fetches_by_name_from_git()?;
    #[cfg(unix)]
    git_fetches_by_name_from_rgit()?;
    Ok(())
}

#[cfg(unix)]
fn git_fetches_by_name_from_rgit() -> Result {
    let dir = fixture("sha1")?;
    let root = dir.path();
    git(root, &["config", "uploadpack.allowRefInWant", "true"])?;
    git(root, &["init", "-b", "main", "client"])?;
    let client = root.join("client");
    let command = format!("--upload-pack='{}' upload-pack", env!("CARGO_BIN_EXE_rgit"));
    let out = git_command(&client)
        .env("GIT_TRACE_PACKET", "1")
        .args([
            "-c",
            "protocol.version=2",
            "fetch",
            &command,
            "..",
            "refs/heads/main:refs/heads/imported",
        ])
        .output()?;
    let trace = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success()
            && trace.contains("want-ref refs/heads/main")
            && trace.contains("wanted-refs"),
        "{trace}"
    );
    assert_eq!(
        git(&client, &["rev-parse", "imported"])?.stdout,
        git(root, &["rev-parse", "HEAD"])?.stdout
    );
    Ok(())
}

// Drive one command per git:// connection. Capture the request before
// handing it to an independent stateless C Git server.
fn exchange(listener: &TcpListener, advert: &[u8], root: Option<&Path>) -> Result<Vec<u8>> {
    let (mut stream, _) = listener.accept()?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut request = Vec::new();
    loop {
        let mut header = [0; 4];
        stream.read_exact(&mut header)?;
        let len = usize::from_str_radix(std::str::from_utf8(&header)?, 16)?;
        let mut data = vec![0; len.saturating_sub(4)];
        stream.read_exact(&mut data)?;
        if data.starts_with(b"git-upload-pack ") {
            stream.write_all(advert)?;
            continue;
        }
        request.extend(header);
        request.extend(data);
        if len == 0 {
            break;
        }
    }
    if let Some(root) = root {
        stream.write_all(&success(upload(root, false, Some(&request))?))?;
    } else {
        stream.write_all(b"0000")?;
    }
    let mut end = [0; 4];
    stream.read_exact(&mut end)?;
    assert_eq!(&end, b"0000");
    Ok(request)
}

// upstream=t5703
fn rgit_fetches_by_name_from_git() -> Result {
    let dir = fixture("sha1")?;
    let root = dir.path();
    git(root, &["config", "uploadpack.allowRefInWant", "true"])?;
    let advert = success(upload(root, false, None)?);
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("git://{}/repo", listener.local_addr()?);
    let server = root.to_path_buf();
    let handle = thread::spawn(move || -> std::result::Result<Vec<u8>, String> {
        exchange(&listener, &advert, Some(&server)).map_err(|e| e.to_string())?;
        exchange(&listener, &advert, Some(&server)).map_err(|e| e.to_string())
    });
    success(rgit(root, &["clone", "--no-checkout", &url, "download"])?);
    let request = handle.join().map_err(|_| "server thread failed")??;
    assert!(String::from_utf8(request)?.contains("want-ref refs/heads/main\n"));
    assert_eq!(
        git(&root.join("download"), &["rev-parse", "HEAD"])?.stdout,
        git(root, &["rev-parse", "HEAD"])?.stdout
    );
    Ok(())
}

// upstream=t5710
#[test]
fn promisor_advertisement_is_opt_in_and_field_limited() -> Result {
    let dir = fixture("sha1")?;
    let root = dir.path();
    for (key, value) in [
        ("remote.cache.url", "https://example.invalid/a,b;c%"),
        ("remote.cache.promisor", "true"),
        ("remote.cache.partialCloneFilter", "blob:none"),
        ("remote.cache.token", "private"),
        ("remote.ordinary.url", "unrelated"),
        ("remote.no_url.promisor", "true"),
    ] {
        git(root, &["config", key, value])?;
    }
    let read = || -> Result<String> { Ok(String::from_utf8(success(upload(root, true, None)?))?) };
    assert!(!read()?.contains("promisor-remote"));
    git(
        root,
        &["config", "uploadpack.advertisePromisorRemote", "true"],
    )?;
    let base = "promisor-remote=name=cache,url=https://example.invalid/a%2cb%3bc%25";
    assert!(read()?.contains(&format!("{base}\n")));
    git(
        root,
        &["config", "promisor.advertiseFields", "partialCloneFilter"],
    )?;
    let advertised = read()?;
    assert!(
        advertised.contains(&format!("{base},partialCloneFilter=blob:none\n")),
        "{advertised}"
    );
    for secret in ["private", "unrelated", "no_url"] {
        assert!(!advertised.contains(secret));
    }
    git(
        root,
        &["config", "--unset", "uploadpack.advertisePromisorRemote"],
    )?;
    git(root, &["config", "--unset", "promisor.advertiseFields"])?;
    git(root, &["config", "promisor.advertise", "true"])?;
    git(
        root,
        &["config", "promisor.sendFields", "partialCloneFilter"],
    )?;
    git(root, &["config", "remote.backup.url", "file:///backup"])?;
    git(root, &["config", "remote.backup.promisor", "true"])?;
    let advertised = read()?;
    assert!(advertised.contains(&format!(
        "{base},partialCloneFilter=blob:none;name=backup,url=file:///backup\n"
    )));
    for (name, ok) in [("cache", true), ("ordinary", false)] {
        let mut request = packet("command=ls-refs\n");
        request.extend(packet(&format!("promisor-remote={name}\n")));
        request.extend(b"00010000");
        assert_eq!(upload(root, true, Some(&request))?.status.success(), ok);
    }
    Ok(())
}

// upstream=t5710
#[test]
fn promisor_acceptance_compares_local_name_and_url() -> Result {
    let dir = fixture("sha1")?;
    let root = dir.path();
    for (name, url) in [
        ("a", "file:///one;two"),
        ("b", "file:///other"),
        ("ordinary", "file:///three"),
    ] {
        git(root, &["config", &format!("remote.{name}.url"), url])?;
        if name != "ordinary" {
            git(
                root,
                &["config", &format!("remote.{name}.promisor"), "true"],
            )?;
        }
    }
    let before = fs::read(root.join(".git/config"))?;
    let records = "name=a,url=file:///one%3btwo;name=b,url=file:///two;name=ordinary,url=file:///three;name=c,url=file:///four";
    for (mode, records, expected) in [
        ("none", records, ""),
        ("knownName", records, "a;b"),
        ("knownUrl", records, "a"),
        ("all", records, "a;b;ordinary;c"),
        ("all", "name=a,url=x,url=y", ""),
        ("all", "name=a", ""),
    ] {
        let mut advert = packet("version 2\n");
        advert.extend(packet("ls-refs\n"));
        advert.extend(packet(&format!("promisor-remote={records}\n")));
        advert.extend(b"0000");
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("git://{}/repo", listener.local_addr()?);
        let handle =
            thread::spawn(move || exchange(&listener, &advert, None).map_err(|e| e.to_string()));
        success(rgit(
            root,
            &[
                "-c",
                &format!("promisor.acceptFromServer={mode}"),
                "ls-remote",
                &url,
            ],
        )?);
        let actual = String::from_utf8(handle.join().map_err(|_| "server thread failed")??)?;
        if expected.is_empty() {
            assert!(!actual.contains("promisor-remote"), "{actual}");
        } else {
            assert!(
                actual.contains(&format!("promisor-remote={expected}\n")),
                "{mode}: {actual}"
            );
        }
    }
    assert_eq!(before, fs::read(root.join(".git/config"))?);
    Ok(())
}

fn push_case(root: &Path, flags: &[&str], refs: &[&str]) -> Result {
    let mut args = vec!["push", "--porcelain"];
    args.extend_from_slice(flags);
    args.push("./remote.git");
    args.extend_from_slice(refs);
    // Both working copies have the same IDs and relative destination URL.
    let expected = git_command(root).args(&args).output()?;
    let actual = rgit(&root.join("ours"), &args)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?}: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(
        String::from_utf8(actual.stdout)?,
        String::from_utf8(expected.stdout)?,
        "{args:?}"
    );
    assert_eq!(
        git(&root.join("ours/remote.git"), &["for-each-ref"])?.stdout,
        git(&root.join("remote.git"), &["for-each-ref"])?.stdout
    );
    Ok(())
}

fn push_fixture(hash: &str) -> Result<tempfile::TempDir> {
    let dir = fixture(hash)?;
    let root = dir.path();
    git(root, &["commit", "--allow-empty", "-m", "next"])?;
    git(root, &["clone", "--no-local", ".", "ours"])?;
    git(&root.join("ours"), &["branch", "other", "HEAD~1"])?;
    for path in [root.to_path_buf(), root.join("ours")] {
        git(
            &path,
            &[
                "init",
                "--bare",
                &format!("--object-format={hash}"),
                "remote.git",
            ],
        )?;
    }
    Ok(dir)
}

// upstream=t5516
#[test]
fn porcelain_push_matches_git_for_every_update_kind() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = push_fixture(hash)?;
        let root = dir.path();
        push_case(root, &[], &["other:staging", "other:main", "v1"])?;
        push_case(root, &[], &["HEAD:main", "v1", ":staging"])?;
        push_case(root, &[], &["other:main", "HEAD:side", "v1"])?;
        push_case(root, &[], &["+other:main"])?;
        push_case(root, &["--force"], &["main", "other:side"])?;
        push_case(root, &["--delete"], &["side"])?;
    }
    Ok(())
}

// upstream=t5516
#[test]
fn porcelain_abbreviates_an_unavailable_remote_tip() -> Result {
    let dir = fixture("sha1")?;
    let root = dir.path();
    git(root, &["init", "-b", "main", "foreign"])?;
    let foreign = root.join("foreign");
    git(&foreign, &["commit", "--allow-empty", "-m", "unrelated"])?;
    for force in [false, true] {
        let mut args = vec!["push", "--porcelain", "--dry-run"];
        if force {
            args.push("--force");
        }
        args.extend(["./foreign", "main"]);
        let actual = rgit(root, &args)?;
        let expected = git_command(root).args(&args).output()?;
        assert_eq!(actual.status.code(), expected.status.code());
        assert_eq!(actual.stdout, expected.stdout);
    }
    Ok(())
}

// upstream=t5516
#[test]
fn porcelain_dry_run_and_atomic_rejections_do_not_publish() -> Result {
    let dir = push_fixture("sha1")?;
    let root = dir.path();
    push_case(root, &["--dry-run"], &["main", "v1"])?;
    push_case(root, &["--atomic"], &["main", "v1"])?;
    push_case(
        root,
        &["--atomic", "--dry-run"],
        &["other:main", "main:new"],
    )?;
    push_case(root, &["--atomic"], &["other:main", "main:new"])?;
    let ours = root.join("ours");
    git(&ours, &["remote", "add", "target", "./remote.git"])?;
    let output = success(rgit(
        &ours,
        &["push", "--porcelain", "--dry-run", "target", "main"],
    )?);
    assert!(output.starts_with(b"To ./remote.git\n="));
    assert!(
        git(&ours, &["for-each-ref", "refs/remotes/target"])?
            .stdout
            .is_empty()
    );
    Ok(())
}

fn history_fixture() -> Result<tempfile::TempDir> {
    let dir = fixture("sha1")?;
    let root = dir.path();
    let commit = |path: &str, msg: &str| -> Result {
        fs::write(root.join(path), msg)?;
        git(root, &["add", path])?;
        git(root, &["commit", "-m", msg])?;
        Ok(())
    };
    git(root, &["switch", "-c", "topic"])?;
    commit("file.txt", "topic one")?;
    commit("file.txt", "topic two")?;
    git(root, &["switch", "main"])?;
    commit("unrelated", "main change")?;
    git(root, &["tag", "-a", "point", "-m", "point"])?;
    git(root, &["merge", "--no-ff", "-m", "integrate", "topic"])?;
    git(root, &["switch", "-c", "discard"])?;
    commit("file.txt", "discarded change")?;
    git(root, &["switch", "main"])?;
    git(
        root,
        &[
            "merge",
            "--no-ff",
            "-s",
            "ours",
            "-m",
            "discard topic",
            "discard",
        ],
    )?;
    git(root, &["branch", "-D", "discard"])?;
    commit("unrelated", "unimportant")?;
    commit("unrelated", "tip")?;
    Ok(dir)
}

fn history_case(mode: &str) -> Result {
    let dir = history_fixture()?;
    let root = dir.path();
    for paths in [
        &["file.txt"][..],
        &["unrelated"],
        &["absent"],
        &["file.txt", "unrelated"],
        &[],
    ] {
        for command in ["log", "rev-list"] {
            let mut args = vec![command, mode];
            if command == "log" {
                args.push("--format=%H");
            }
            args.extend(["HEAD", "--"]);
            args.extend_from_slice(paths);
            let ids = |output| -> Result<Vec<String>> {
                let mut lines: Vec<_> = String::from_utf8(success(output))?
                    .lines()
                    .map(str::to_owned)
                    .collect();
                lines.sort();
                Ok(lines)
            };
            assert_eq!(
                ids(rgit(root, &args)?)?,
                ids(git(root, &args)?)?,
                "{args:?}"
            );
        }
    }
    let args = [
        "rev-list",
        mode,
        "--count",
        "--skip=1",
        "--max-count=2",
        "HEAD",
        "--",
        "file.txt",
    ];
    assert_eq!(success(rgit(root, &args)?), git(root, &args)?.stdout);
    Ok(())
}

// upstream=t6012
#[test]
fn full_history_visits_every_parent() -> Result {
    history_case("--full-history")
}

// upstream=t6012
#[test]
fn simplify_merges_rewrites_redundant_parents() -> Result {
    history_case("--simplify-merges")
}

// upstream=t6012
#[test]
fn simplify_by_decoration_keeps_named_commits() -> Result {
    history_case("--simplify-by-decoration")
}
