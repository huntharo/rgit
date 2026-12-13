//! PWR-693. Independent black-box transport fixtures, with no external network.
use crate::support::{Result, fixture, git, git_command, rgit};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

fn command(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES");
    cmd
}

fn ok(root: &Path, args: &[&str]) -> Result<Output> {
    let out = rgit(root, args)?;
    assert!(out.status.success(), "{args:?} {out:?}");
    Ok(out)
}

fn refused(out: Output, reason: &str) {
    assert_eq!(out.status.code(), Some(128), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(reason),
        "{out:?}"
    );
}

fn compare(root: &Path, args: &[&str]) -> Result {
    let expected = git(&root.join("control"), args)?;
    let actual = git(&root.join("native"), args)?;
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    Ok(())
}

fn clones(root: &Path, args: &[&str]) -> Result {
    git(root, &[args, &["control"]].concat())?;
    ok(root, &[args, &["native"]].concat())?;
    compare_clones(root)
}

fn compare_clones(root: &Path) -> Result {
    compare(
        root,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname) %(symref)",
        ],
    )?;
    compare(root, &["rev-parse", "HEAD"])?;
    git(&root.join("native"), &["fsck", "--strict"])?;
    Ok(())
}

fn advance(root: &Path) -> Result {
    fs::write(root.join("file.txt"), b"updated\n")?;
    git(root, &["commit", "-am", "advance"])?;
    Ok(())
}

// upstream=t5604
#[test]
fn shared_and_reference_deduplicate_then_dissociate() -> Result {
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    git(root, &["repack", "-ad"])?;
    // Git for Windows uses forward slashes for --reference but can preserve
    // the source spelling for --shared. Give the control one spelling.
    let source = dunce::canonicalize(root)?;
    let source = source.to_str().ok_or("non-UTF8 test root")?;
    #[cfg(windows)]
    let normalized = source.replace('\\', "/");
    #[cfg(windows)]
    let reference = normalized.as_str();
    #[cfg(not(windows))]
    let reference = source;
    let args = [
        "clone",
        "-ls",
        "--reference",
        reference,
        "--reference",
        reference,
    ];
    git(root, &[&args[..], &[reference, "control"]].concat())?;
    // rgit must emit one line even with mixed separators.
    ok(root, &[&args[..], &[source, "native"]].concat())?;
    compare_clones(root)?;
    for name in ["control", "native"] {
        let data = fs::read_to_string(root.join(name).join(".git/objects/info/alternates"))?;
        assert_eq!(data.lines().count(), 1, "{name}: {data:?}");
        assert_eq!(
            Path::new(data.trim()).canonicalize()?,
            root.join(".git/objects").canonicalize()?
        );
    }
    ok(
        root,
        &["clone", "--shared", "--dissociate", ".", "independent"],
    )?;
    assert!(
        !root
            .join("independent/.git/objects/info/alternates")
            .exists()
    );
    git(&root.join("independent"), &["fsck", "--strict"])?;
    Ok(())
}

// upstream=t5606
#[test]
fn custom_clone_origin_overrides_config_and_drives_fetch() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = fixture(hash)?;
        let root = tmp.path();
        clones(
            root,
            &[
                "-c",
                "clone.defaultRemoteName=backup",
                "clone",
                "-o",
                "team",
                ".",
            ],
        )?;
        for key in [
            "branch.main.remote",
            "branch.main.merge",
            "remote.team.fetch",
        ] {
            compare(root, &["config", "--get", key])?;
        }
        advance(root)?;
        for name in ["control", "native"] {
            git(
                &root.join(name),
                &["remote", "add", "secondary", "../unused"],
            )?;
        }
        git(&root.join("control"), &["fetch"])?;
        ok(&root.join("native"), &["fetch"])?;
        let list = ["ls-remote", "--heads"];
        assert_eq!(
            ok(&root.join("native"), &list)?.stdout,
            git(&root.join("control"), &list)?.stdout
        );
        compare(root, &["rev-parse", "team/main"])?;
        ok(
            root,
            &[
                "-c",
                "clone.defaultRemoteName=backup",
                "clone",
                "--bare",
                ".",
                "bare",
            ],
        )?;
        git(
            &root.join("bare"),
            &["config", "--get", "remote.backup.url"],
        )?;
        assert!(
            !rgit(root, &["clone", "-o", "bad..name", ".", "bad"])?
                .status
                .success()
        );
        assert!(!root.join("bad").exists());
    }
    Ok(())
}

// upstream=t5607
#[test]
fn bundle_clone_discovery_incremental_fetch_and_corrupt_pack() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = fixture(hash)?;
        let root = tmp.path();
        git(root, &["bundle", "create", "base.bundle", "--all"])?;
        let args = ["ls-remote", "base.bundle"];
        assert_eq!(ok(root, &args)?.stdout, git(root, &args)?.stdout);
        clones(root, &["clone", "--single-branch", "base.bundle"])?;
        advance(root)?;
        git(root, &["bundle", "create", "next.bundle", "main", "^other"])?;
        let fetch = ["fetch", "../next.bundle", "main:refs/remotes/origin/main"];
        git(&root.join("control"), &fetch)?;
        ok(&root.join("native"), &fetch)?;
        compare(root, &["rev-parse", "origin/main"])?;
        git(&root.join("native"), &["fsck", "--strict"])?;
        let mut bytes = fs::read(root.join("base.bundle"))?;
        *bytes.last_mut().ok_or("empty bundle")? ^= 1;
        fs::write(root.join("broken.bundle"), bytes)?;
        for bundle in ["next.bundle", "broken.bundle"] {
            let args = ["clone", bundle, "broken"];
            assert!(!git_command(root).args(args).output()?.status.success());
            assert!(!rgit(root, &args)?.status.success());
            assert!(!root.join("broken").exists());
        }
    }
    Ok(())
}

// upstream=t5610
#[test]
fn detached_source_keeps_unbranched_commit() -> Result {
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    git(root, &["checkout", "--detach"])?;
    advance(root)?;
    clones(root, &["clone", "--no-local", "."])?;
    for name in ["control", "native"] {
        assert_eq!(
            git_command(&root.join(name))
                .args(["symbolic-ref", "-q", "HEAD"])
                .output()?
                .status
                .code(),
            Some(1)
        );
        assert_eq!(fs::read(root.join(name).join("file.txt"))?, b"updated\n");
    }
    Ok(())
}

// upstream=t5611
#[test]
fn clone_config_multivars_fetch_mapping_and_shallow_precedence() -> Result {
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    advance(root)?;
    git(root, &["update-ref", "refs/review/topic", "HEAD"])?;
    clones(
        root,
        &[
            "clone",
            "-c",
            "core.foo",
            "-c",
            "core.foo=two words",
            "-c",
            "remote.origin.fetch=+refs/review/*:refs/remotes/origin/review/*",
            ".",
        ],
    )?;
    compare(root, &["config", "--get-all", "core.foo"])?;
    compare(root, &["config", "--get-all", "remote.origin.fetch"])?;
    git(root, &["clone", "--no-local", "--depth=1", ".", "shallow"])?;
    for (policy, flag) in [("true", "--no-local"), ("false", "--reject-shallow")] {
        let setting = format!("clone.rejectShallow={policy}");
        let args = ["-c", &setting, "clone", flag, "shallow", "bad"];
        assert!(!git_command(root).args(args).output()?.status.success());
        refused(rgit(root, &args)?, "shallow");
        assert!(!root.join("bad").exists());
    }
    ok(
        root,
        &[
            "-c",
            "clone.rejectShallow=true",
            "clone",
            "--no-reject-shallow",
            "shallow",
            "accepted",
        ],
    )?;
    assert_eq!(
        fs::read(root.join("accepted/.git/shallow"))?,
        fs::read(root.join("shallow/.git/shallow"))?
    );
    Ok(())
}

// upstream=t5613
#[test]
fn relative_alternate_chain_reads_packed_objects_and_detects_loss() -> Result {
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    git(root, &["repack", "-ad"])?;
    for (name, source) in [
        ("middle", "../../../.git/objects"),
        ("leaf", "../../../middle/.git/objects"),
    ] {
        git(root, &["init", name])?;
        fs::write(
            root.join(name).join(".git/objects/info/alternates"),
            format!("# store\n\n{source}\n"),
        )?;
    }
    let id = String::from_utf8(git(root, &["rev-parse", "HEAD:file.txt"])?.stdout)?;
    let args = ["cat-file", "blob", id.trim()];
    let leaf = root.join("leaf");
    assert_eq!(ok(&leaf, &args)?.stdout, git(&leaf, &args)?.stdout);
    fs::remove_file(root.join("middle/.git/objects/info/alternates"))?;
    assert!(!git_command(&leaf).args(args).output()?.status.success());
    assert!(!rgit(&leaf, &args)?.status.success());
    Ok(())
}

// upstream=t5615
#[test]
fn environment_alternates_are_scoped_to_the_object_query() -> Result {
    let tmp = fixture("sha256")?;
    let root = tmp.path();
    let child = root.join("consumer");
    git(root, &["init", "--object-format=sha256", "consumer"])?;
    git(root, &["repack", "-ad"])?;
    let id = git(root, &["rev-parse", "HEAD:file.txt"])?.stdout;
    let stores = std::env::join_paths([child.join(".git/objects"), root.join(".git/objects")])?;
    for paths in [
        stores,
        "../.git/objects".into(),
        "\"../.git/objects\"".into(),
        "".into(),
    ] {
        let run = |mut c: Command| -> Result<Output> {
            c.args(["cat-file", "--batch-check"])
                .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &paths);
            input(c, &id)
        };
        let actual = run(command(&child))?;
        let expected = run(git_command(&child))?;
        assert!(
            expected.status.success() && actual.status.success(),
            "{actual:?} {expected:?}"
        );
        assert_eq!(actual.stdout, expected.stdout, "{paths:?}");
        assert_eq!(actual.stdout.ends_with(b" missing\n"), paths.is_empty());
    }
    assert!(!child.join(".git/objects/info/alternates").exists());
    Ok(())
}

// upstream=t5618
#[test]
fn alternate_ref_prefix_and_exclusion_use_borrowed_commits() -> Result {
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    advance(root)?;
    git(root, &["clone", "--shared", ".", "consumer"])?;
    let child = root.join("consumer");
    for args in [
        &["rev-list", "--alternate-refs"][..],
        &["rev-list", "HEAD", "--not", "--alternate-refs"],
    ] {
        assert_eq!(ok(&child, args)?.stdout, git(&child, args)?.stdout);
    }
    git(
        &child,
        &["config", "core.alternateRefsPrefixes", "refs/heads/other"],
    )?;
    let args = ["rev-list", "--alternate-refs"];
    assert_eq!(ok(&child, &args)?.stdout, git(&child, &args)?.stdout);
    git(&child, &["config", "core.alternateRefsCommand", "disabled"])?;
    refused(rgit(&child, &args)?, "alternateRefsCommand");
    Ok(())
}

// upstream=t5619
#[test]
fn relative_submodule_cannot_override_file_policy() -> Result {
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    git(
        root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "./",
            "nested",
        ],
    )?;
    git(root, &["commit", "-m", "nested"])?;
    clones(root, &["clone", "."])?;
    let args = [
        "-c",
        "protocol.file.allow=never",
        "submodule",
        "update",
        "--init",
    ];
    assert!(
        !git_command(&root.join("control"))
            .args(args)
            .output()?
            .status
            .success()
    );
    refused(rgit(&root.join("native"), &args)?, "ProtocolPolicy");
    assert!(!root.join("native/nested/.git").exists());
    Ok(())
}

// upstream=t5620
#[test]
fn filtered_clone_materializes_only_requested_history_blob() -> Result {
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    advance(root)?;
    git(root, &["config", "uploadpack.allowfilter", "true"])?;
    git(root, &["config", "uploadpack.allowanysha1inwant", "true"])?;
    let args = [
        "clone",
        "--no-local",
        "--no-checkout",
        "--filter=blob:none",
        "--single-branch",
        "--branch=main",
        ".",
    ];
    git(root, &[&args[..], &["control"]].concat())?;
    ok(root, &[&args[..], &["native"]].concat())?;
    let first = String::from_utf8(git(root, &["rev-parse", "HEAD~:file.txt"])?.stdout)?;
    let last = String::from_utf8(git(root, &["rev-parse", "HEAD:file.txt"])?.stdout)?;
    let offline = |name: &str, id: &str| -> Result<bool> {
        Ok(git_command(&root.join(name))
            .env("GIT_NO_LAZY_FETCH", "1")
            .args(["cat-file", "-e", id.trim()])
            .output()?
            .status
            .success())
    };
    for name in ["control", "native"] {
        assert!(!offline(name, &first)? && !offline(name, &last)?);
    }
    let read = ["cat-file", "blob", first.trim()];
    assert_eq!(
        ok(&root.join("native"), &read)?.stdout,
        git(&root.join("control"), &read)?.stdout
    );
    for name in ["control", "native"] {
        assert!(offline(name, &first)? && !offline(name, &last)?);
    }
    ok(&root.join("native"), &["backfill"])?;
    assert!(offline("native", &last)?);
    let control = root.join("control");
    if git_command(&control)
        .args(["backfill", "-h"])
        .output()?
        .status
        .success()
    {
        git(&control, &["backfill"])?;
        assert!(offline("control", &last)?);
    }
    assert!(!root.join("native/file.txt").exists());
    Ok(())
}

// upstream=t5621
#[test]
fn revision_clone_detaches_without_tracking_refs_or_fetch_mapping() -> Result {
    for (revision, options) in [
        ("HEAD", vec![]),
        ("refs/heads/other", vec!["--depth=1"]),
        ("refs/tags/v1", vec![]),
        ("oid", vec!["--bare"]),
        ("refs/heads/main", vec!["--ref-format=reftable"]),
    ] {
        let tmp = fixture("sha1")?;
        let root = tmp.path();
        advance(root)?;
        let id = String::from_utf8(git(root, &["rev-parse", "HEAD~"])?.stdout)?;
        let revision = if revision == "oid" {
            id.trim()
        } else {
            revision
        };
        let args = [
            &["clone", "--no-local", "--revision", revision, "."][..],
            &options,
        ]
        .concat();
        // Older Git versions predate clone --revision.
        if String::from_utf8_lossy(&git_command(root).args(["clone", "-h"]).output()?.stdout)
            .contains("revision <")
        {
            clones(root, &args)?;
        } else {
            ok(root, &[&args[..], &["native"]].concat())?;
        }
        let native = root.join("native");
        assert_eq!(
            git(&native, &["rev-parse", "HEAD"])?.stdout,
            git(root, &["rev-parse", &format!("{revision}^{{commit}}")])?.stdout
        );
        assert!(git(&native, &["for-each-ref"])?.stdout.is_empty());
        assert_eq!(
            git_command(&native)
                .args(["config", "--get", "remote.origin.fetch"])
                .output()?
                .status
                .code(),
            Some(1)
        );
        if options.contains(&"--depth=1") {
            assert!(native.join(".git/shallow").exists());
        }
    }
    let tmp = fixture("sha256")?;
    for invalid in ["refs/heads/absent", "abcd1234"] {
        refused(
            rgit(tmp.path(), &["clone", "--revision", invalid, ".", "bad"])?,
            "revision",
        );
        assert!(!tmp.path().join("bad").exists());
    }
    Ok(())
}

fn input(mut cmd: Command, bytes: &[u8]) -> Result<Output> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing stdin")?
        .write_all(bytes)?;
    Ok(child.wait_with_output()?)
}

fn packets(records: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for record in records {
        out.extend_from_slice(format!("{:04x}", record.len() + 4).as_bytes());
        out.extend_from_slice(record);
    }
    out
}

fn request(name: &str, args: &[&[u8]]) -> Vec<u8> {
    let mut data = packets(&[format!("command={name}\n").as_bytes()]);
    data.extend_from_slice(b"0001");
    data.extend(packets(args));
    data.extend_from_slice(b"0000");
    data
}

fn service(root: &Path, native: bool, version: u8, args: &[&str], data: &[u8]) -> Result<Output> {
    let mut cmd = if native {
        command(root)
    } else {
        git_command(root)
    };
    cmd.env("GIT_PROTOCOL", format!("version={version}"))
        .args(args);
    input(cmd, data)
}

// upstream=t5700
#[test]
fn version_one_smart_http_clone_fetch_and_push() -> Result {
    use crate::transport_http::Server;
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    let args = ["upload-pack", "--advertise-refs", "."];
    for native in [false, true] {
        let ad = service(root, native, 1, &args, b"")?;
        assert!(
            ad.status.success() && ad.stdout.starts_with(b"000eversion 1\n"),
            "{ad:?}"
        );
    }
    git(root, &["clone", "--bare", ".", "server.git"])?;
    let server = Server::start(root, None, true)?;
    let url = server.url.as_str();
    clones(root, &["-c", "protocol.version=1", "clone", url])?;
    advance(root)?;
    ok(
        root,
        &[
            "-c",
            "protocol.version=1",
            "push",
            url,
            "main:refs/heads/next",
        ],
    )?;
    for name in ["control", "native"] {
        let path = root.join(name);
        let args = ["-c", "protocol.version=1", "fetch", "origin"];
        if name == "control" {
            git(&path, &args)?;
        } else {
            ok(&path, &args)?;
        }
    }
    compare(root, &["rev-parse", "origin/next"])?;
    server.finish();
    Ok(())
}

// upstream=t5701
#[test]
fn serve_v2_scopes_prefixes_and_object_info() -> Result {
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    let rpc = ["upload-pack", "--stateless-rpc", "."];
    let list = request("ls-refs", &[b"ref-prefix refs/tags/\n", b"peel\n"]);
    let expected = service(root, false, 2, &rpc, &list)?;
    assert!(
        expected.status.success() && String::from_utf8_lossy(&expected.stdout).contains("peeled:")
    );
    assert_eq!(service(root, true, 2, &rpc, &list)?.stdout, expected.stdout);
    let oid = git(root, &["rev-parse", "HEAD:file.txt"])?.stdout;
    let info = request(
        "object-info",
        &[b"size\n", &[b"oid ".as_slice(), &oid].concat()],
    );
    refused(service(root, true, 2, &rpc, &info)?, "unsupported");
    git(root, &["config", "transfer.advertiseObjectInfo", "true"])?;
    let expected = service(root, false, 2, &rpc, &info)?;
    let actual = service(root, true, 2, &rpc, &info)?;
    assert!(
        actual.status.success() && actual.stdout.starts_with(b"0008size"),
        "{actual:?}"
    );
    if expected.status.success() {
        assert_eq!(actual.stdout, expected.stdout);
    }
    let bad = request("object-info", &[b"size\n", b"oid abc\n"]);
    let out = service(root, true, 2, &rpc, &bad)?;
    assert!(out.stdout.is_empty() && !out.status.success());
    Ok(())
}

// upstream=t5705
#[test]
fn session_identifier_is_opt_in_on_each_service() -> Result {
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    for enabled in [false, true] {
        git(
            root,
            &[
                "config",
                "transfer.advertiseSID",
                if enabled { "true" } else { "false" },
            ],
        )?;
        for (version, name) in [
            (0, "upload-pack"),
            (1, "upload-pack"),
            (2, "upload-pack"),
            (1, "receive-pack"),
        ] {
            let args = [name, "--advertise-refs", "."];
            for native in [false, true] {
                let ad = service(root, native, version, &args, b"")?;
                assert!(ad.status.success(), "{ad:?}");
                let text = String::from_utf8_lossy(&ad.stdout);
                assert_eq!(
                    text.matches("session-id=").count(),
                    usize::from(enabled),
                    "{name} {native} {text}"
                );
            }
        }
    }
    let mut list = packets(&[b"command=ls-refs\n", b"session-id=fixture-03\n"]);
    list.extend_from_slice(b"00010000");
    let out = service(
        root,
        true,
        2,
        &["upload-pack", "--stateless-rpc", "."],
        &list,
    )?;
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("refs/heads/main"),
        "{out:?}"
    );
    Ok(())
}

fn advertise_bundle(root: &Path) -> Result {
    for (key, value) in [
        ("uploadpack.advertiseBundleURIs", "true"),
        ("bundle.version", "1"),
        ("bundle.mode", "all"),
        ("bundle.only.uri", "file:///untrusted.bundle"),
    ] {
        git(root, &["config", key, value])?;
    }
    Ok(())
}

fn bundle_policy(root: &Path, url: &str) -> Result {
    let args = ["-c", "transfer.bundleURI=true", "clone", url, "denied"];
    refused(rgit(root, &args)?, "invalid or prohibited bundle URI");
    assert!(!root.join("denied").exists());
    Ok(())
}

// upstream=t5730
#[test]
fn bundle_uri_file_opt_in_and_server_records() -> Result {
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    advertise_bundle(root)?;
    let rpc = ["upload-pack", "--stateless-rpc", "."];
    let query = request("bundle-uri", &[]);
    let ad = service(root, true, 2, &rpc, &query)?;
    assert!(ad.status.success(), "{ad:?}");
    assert!(
        String::from_utf8_lossy(&ad.stdout).contains("bundle.only.uri=file:///untrusted.bundle")
    );
    let expected = service(root, false, 2, &rpc, &query)?;
    if expected.status.success() {
        assert_eq!(ad.stdout, expected.stdout);
    }
    ok(
        root,
        &["-c", "transfer.bundleURI=false", "clone", ".", "ordinary"],
    )?;
    bundle_policy(root, ".")
}

// upstream=t5731
#[test]
fn daemon_bundle_discovery_uses_a_fresh_v2_exchange() -> Result {
    use std::{
        io::Read,
        net::{TcpListener, TcpStream},
        time::Duration,
    };
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    fn packet_size(prefix: &[u8]) -> std::io::Result<usize> {
        std::str::from_utf8(prefix)
            .ok()
            .and_then(|s| usize::from_str_radix(s, 16).ok())
            .filter(|len| *len >= 4)
            .ok_or_else(|| std::io::Error::other("invalid packet size"))
    }
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let addr = listener.local_addr()?;
    let worker = std::thread::spawn(move || -> std::io::Result<Vec<Vec<u8>>> {
        let mut commands = Vec::new();
        for stream in listener.incoming() {
            let mut stream = stream?;
            stream.set_read_timeout(Some(Duration::from_secs(10)))?;
            stream.set_write_timeout(Some(Duration::from_secs(10)))?;
            let mut prefix = [0; 4];
            if stream.read(&mut prefix[..1])? == 0 {
                break;
            }
            stream.read_exact(&mut prefix[1..])?;
            let size = packet_size(&prefix)?;
            let mut hello = vec![0; size - 4];
            stream.read_exact(&mut hello)?;
            assert!(hello.starts_with(b"git-upload-pack /project.git\0host="));
            if hello.ends_with(b"\0\0version=1\0") {
                stream.write_all(b"000eversion 1\n0000")?;
                commands.push(b"version 1".to_vec());
                continue;
            }
            assert!(hello.ends_with(b"\0\0version=2\0"));
            stream.write_all(&packets(&[
                b"version 2\n",
                b"ls-refs=unborn\n",
                b"fetch=shallow\n",
                b"bundle-uri\n",
            ]))?;
            stream.write_all(b"0000")?;
            let mut command = Vec::new();
            loop {
                stream.read_exact(&mut prefix)?;
                if &prefix == b"0000" {
                    break;
                }
                if &prefix == b"0001" {
                    continue;
                }
                let size = packet_size(&prefix)?;
                let mut data = vec![0; size - 4];
                stream.read_exact(&mut data)?;
                if command.is_empty() {
                    command = data;
                }
            }
            if command.starts_with(b"command=bundle-uri") {
                stream.write_all(&packets(&[b"bundle.only.uri=file:///untrusted.bundle"]))?;
            }
            stream.write_all(b"0000")?;
            commands.push(command);
        }
        Ok(commands)
    });
    let endpoint = format!("git://{addr}/project.git");
    let legacy = rgit(root, &["-c", "protocol.version=1", "ls-remote", &endpoint]);
    let result = bundle_policy(root, &endpoint);
    drop(TcpStream::connect(addr)?);
    let commands = worker.join().map_err(|_| "daemon worker failed")??;
    let legacy = legacy?;
    assert!(legacy.status.success(), "{legacy:?}");
    assert_eq!(
        commands,
        [
            b"version 1".to_vec(),
            b"command=ls-refs\n".to_vec(),
            b"command=bundle-uri\n".to_vec()
        ]
    );
    result
}

// upstream=t5732
#[test]
fn smart_http_bundle_opt_in_preserves_normal_discovery() -> Result {
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    git(root, &["clone", "--bare", ".", "server.git"])?;
    advertise_bundle(&root.join("server.git"))?;
    let server = crate::transport_http::Server::start(root, None, true)?;
    let url = server.url.as_str();
    let args = ["ls-remote", "--symref", url];
    assert_eq!(ok(root, &args)?.stdout, git(root, &args)?.stdout);
    ok(
        root,
        &["-c", "transfer.bundleURI=false", "clone", url, "without"],
    )?;
    bundle_policy(root, url)?;
    server.finish();
    Ok(())
}

// upstream=t5801
#[test]
fn remote_helpers_do_not_fall_through_to_native_endpoints_or_plugins() -> Result {
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    git(root, &["remote", "add", "custom", "."])?;
    git(root, &["config", "remote.custom.vcs", "testgit"])?;
    for args in [
        &["fetch", "custom"][..],
        &["push", "custom", "HEAD:refs/heads/leak"],
        &["clone", "testgit::.", "denied"],
    ] {
        refused(rgit(root, args)?, "RemoteHelper");
    }
    refused(
        rgit(root, &["remote-testgit", "custom", "."])?,
        "external remote helpers",
    );
    assert!(!root.join("denied").exists());
    assert!(
        git(
            root,
            &["for-each-ref", "refs/heads/leak", "refs/remotes/custom"]
        )?
        .stdout
        .is_empty()
    );
    Ok(())
}

fn denied_protocol(name: &str, endpoint: &str) -> Result {
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    // C Git can truncate FETCH_HEAD before it checks the transport.
    let control = fixture("sha1")?;
    let specific = format!("protocol.{name}.allow=never");
    for args in [
        vec!["clone", "--bare", endpoint, "denied"],
        vec!["fetch", endpoint, "main"],
        vec!["push", endpoint, "HEAD:refs/heads/rejected"],
    ] {
        let params = [&["-c", "protocol.allow=always", "-c", &specific][..], &args].concat();
        let expected = git_command(control.path()).args(&params).output()?;
        assert!(
            !expected.status.success()
                && String::from_utf8_lossy(&expected.stderr).contains("not allowed"),
            "{expected:?}"
        );
        let reason = if name == "git" && args[0] == "push" {
            "read-only"
        } else {
            "ProtocolPolicy"
        };
        refused(rgit(root, &params)?, reason);
        refused(
            command(root)
                .env("GIT_ALLOW_PROTOCOL", "none")
                .args(&args)
                .output()?,
            reason,
        );
        let user = format!("protocol.{name}.allow=user");
        refused(
            command(root)
                .env("GIT_PROTOCOL_FROM_USER", "0")
                .args(["-c", &user])
                .args(&args)
                .output()?,
            reason,
        );
        assert!(!root.join("denied").exists());
        assert!(!root.join(".git/FETCH_HEAD").exists());
    }
    Ok(())
}

// upstream=t5810
#[test]
fn file_policy_environment_precedes_specific_and_global_defaults() -> Result {
    denied_protocol("file", ".")?;
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    let out = command(root)
        .env("GIT_ALLOW_PROTOCOL", "git:file")
        .env("GIT_PROTOCOL_FROM_USER", "0")
        .args([
            "-c",
            "protocol.file.allow=never",
            "clone",
            "--bare",
            ".",
            "allowed",
        ])
        .output()?;
    assert!(out.status.success(), "{out:?}");
    git(&root.join("allowed"), &["fsck", "--strict"])?;
    Ok(())
}

// upstream=t5811
#[test]
fn daemon_denial_precedes_dial_and_push_stays_read_only() -> Result {
    denied_protocol("git", "git://127.0.0.1:1/project.git")
}

// upstream=t5812
#[test]
fn http_policy_denies_discovery_and_receive() -> Result {
    denied_protocol("http", "http://127.0.0.1:1/project.git")
}

// upstream=t5813
#[test]
fn ssh_policy_applies_to_urls_and_scp_spelling() -> Result {
    for endpoint in [
        "ssh://127.0.0.1:1/project.git",
        "git+ssh://127.0.0.1:1/project.git",
        "ssh+git://127.0.0.1:1/project.git",
        "127.0.0.1:project.git",
    ] {
        denied_protocol("ssh", endpoint)?;
    }
    Ok(())
}

// upstream=t5814
#[test]
fn ext_helper_is_refused_even_when_allowed_by_configuration() -> Result {
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    for allow in ["never", "always"] {
        let setting = format!("protocol.ext.allow={allow}");
        for args in [
            vec!["clone", "ext::disabled", "denied"],
            vec!["fetch", "ext::disabled"],
            vec!["push", "ext::disabled", "main"],
        ] {
            let out = command(root)
                .env("GIT_ALLOW_PROTOCOL", "ext")
                .args(["-c", &setting])
                .args(args)
                .output()?;
            refused(out, "RemoteHelper");
        }
    }
    assert!(!root.join("denied").exists());
    Ok(())
}

// upstream=t9850
#[test]
fn shell_dispatch_is_refused_but_native_upload_pack_is_available() -> Result {
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    for args in [
        &["shell"][..],
        &["shell", "-c", "git-upload-pack '.'"],
        &["shell", "-c", "unrecognized"],
    ] {
        refused(rgit(root, args)?, "shell is unsupported");
    }
    let args = ["upload-pack", "--stateless-rpc", "."];
    let query = request("ls-refs", &[b"symrefs\n", b"ref-prefix HEAD\n"]);
    let actual = service(root, true, 2, &args, &query)?;
    assert!(
        actual.status.success()
            && String::from_utf8_lossy(&actual.stdout).contains("symref-target:refs/heads/main")
    );
    assert_eq!(
        actual.stdout,
        service(root, false, 2, &args, &query)?.stdout
    );
    Ok(())
}
