//! Transport P1, batch two. Independent stores and loopback-only wire fixtures.
use crate::{
    support::{Result, fixture, git, git_command, rgit},
    transport_http::Server,
};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Output},
    thread,
    time::Duration,
};

fn refs(root: &Path) -> Result<Vec<u8>> {
    Ok(git(root, &["for-each-ref", "--format=%(refname) %(objectname)"])?.stdout)
}

fn commit(root: &Path, msg: &str) -> Result {
    git(root, &["commit", "--allow-empty", "-m", msg])?;
    Ok(())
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

fn command(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS");
    cmd
}

struct Pair {
    control: PathBuf,
    ours: PathBuf,
}

impl Pair {
    fn clones(root: &Path, source: &str, flags: &[&str]) -> Result<Self> {
        for name in ["control", "ours"] {
            git(
                root,
                &[&["clone", "--no-local"][..], flags, &[source, name]].concat(),
            )?;
        }
        Ok(Self {
            control: root.join("control"),
            ours: root.join("ours"),
        })
    }
    fn both(&self, args: &[&str]) -> Result {
        git(&self.control, args)?;
        git(&self.ours, args)?;
        Ok(())
    }
    fn check(&self, args: &[&str], success: bool) -> Result<(Output, Output)> {
        let expected = git_command(&self.control)
            .env("NO_PROXY", "*")
            .args(args)
            .output()?;
        let actual = rgit(&self.ours, args)?;
        assert_eq!(
            expected.status.success(),
            success,
            "git {args:?} {expected:?}"
        );
        assert_eq!(
            actual.status.code(),
            expected.status.code(),
            "{args:?} {actual:?} vs {expected:?}"
        );
        assert_eq!(refs(&self.ours)?, refs(&self.control)?, "{args:?}");
        Ok((expected, actual))
    }
}

fn smart(root: &Path) -> Result<Server> {
    git(root, &["clone", "--bare", ".", "server.git"])?;
    git(
        &root.join("server.git"),
        &["config", "http.receivepack", "true"],
    )?;
    Server::start(root, None, false)
}

// upstream=t5539
#[test]
fn smart_http_deepen_moves_the_cut_one_generation() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    commit(root, "second")?;
    commit(root, "third")?;
    let server = smart(root)?;
    let p = Pair::clones(root, &server.url, &["--depth=1"])?;
    p.check(&["fetch", "--deepen=1", "origin"], true)?;
    let history = ["rev-list", "HEAD"];
    assert_eq!(
        git(&p.ours, &history)?.stdout,
        git(&p.control, &history)?.stdout
    );
    assert_eq!(
        fs::read(p.ours.join(".git/shallow"))?,
        git(root, &["rev-parse", "HEAD~1"])?.stdout
    );
    git(&p.ours, &["fsck", "--strict"])?;
    server.finish();
    Ok(())
}

// Serve a fixed response or an upload-pack advertisement. Record requests
// through the final client close, even if a client refuses before the POST.
fn exchange<T>(
    status: &str,
    kind: &str,
    body: &[u8],
    run: impl FnOnce(&str) -> Result<T>,
) -> Result<(T, Vec<Vec<u8>>)> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let addr = listener.local_addr()?;
    thread::scope(|scope| -> Result<_> {
        let worker=scope.spawn(move || ->std::io::Result<_>{
            let mut requests=Vec::new();
            for stream in listener.incoming(){
                let mut socket=stream?;
                socket.set_read_timeout(Some(Duration::from_secs(10)))?;
                socket.set_write_timeout(Some(Duration::from_secs(10)))?;
                let mut reader=BufReader::new(&socket);
                let mut first=String::new();
                if reader.read_line(&mut first)?==0 {break}
                let mut length=0;
                for line in reader.by_ref().lines(){
                    let line=line?;
                    if line.is_empty(){break}
                    if let Some((k,v))=line.split_once(':') && k.eq_ignore_ascii_case("content-length"){
                        length=v.trim().parse().map_err(std::io::Error::other)?;
                    }
                }
                let mut request=first.into_bytes();
                let start=request.len();
                request.resize(start+length,0);
                reader.read_exact(&mut request[start..])?;
                requests.push(request);
                let mut reply=format!("HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",body.len()).into_bytes();
                reply.extend_from_slice(body);
                socket.write_all(&reply)?;
            }
            Ok(requests)
        });
        let result = run(&format!("http://{addr}/server.git"));
        drop(TcpStream::connect(addr)?);
        let requests = worker.join().map_err(|_| "HTTP fixture panicked")??;
        Ok((result?, requests))
    })
}

// upstream=t5540
#[test]
fn dumb_push_stops_before_webdav_mutations() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    git(root, &["update-server-info"])?;
    let (out, requests) = exchange(
        "200 OK",
        "text/plain",
        &fs::read(root.join(".git/info/refs"))?,
        |url| rgit(root, &["push", url, "main"]),
    )?;
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(requests.len(), 1);
    assert!(requests[0].starts_with(b"GET /server.git/info/refs?service=git-receive-pack "));
    Ok(())
}

// Push to two independent receivers. Each CGI service gets its own project root.
fn compare_http_push(root: &Path, shallow: bool, hide: bool, args: &[&str]) -> Result {
    let mut stores = Vec::new();
    for name in ["control", "ours"] {
        git(root, &["clone", "--no-local", ".", name])?;
        let work = root.join(name);
        let server = smart(&work)?;
        let bare = work.join("server.git");
        if hide {
            commit(&work, "shared but hidden")?;
            git(&work, &["push", "./server.git", "main:other"])?;
            git(&bare, &["config", "receive.hideRefs", "refs/heads/other"])?;
            assert_eq!(
                git(&bare, &["rev-parse", "other"])?.stdout,
                git(&work, &["rev-parse", "main"])?.stdout
            );
            let ad = git(&bare, &["receive-pack", "--advertise-refs", "."])?;
            assert!(!String::from_utf8_lossy(&ad.stdout).contains("refs/heads/other"));
        }
        let sender = if shallow {
            git(&work, &["clone", "--depth=1", &server.url, "sender"])?;
            work.join("sender")
        } else {
            work
        };
        commit(&sender, "publish")?;
        git(&sender, &["remote", "set-url", "origin", &server.url])?;
        if name == "control" {
            git(&sender, args)?;
        } else {
            ok(&sender, args)?;
        }
        server.finish();
        assert_eq!(
            git(&bare, &["rev-parse", "main"])?.stdout,
            git(&sender, &["rev-parse", "HEAD"])?.stdout
        );
        git(&bare, &["fsck", "--strict"])?;
        stores.push(refs(&bare)?);
    }
    assert_eq!(stores[0], stores[1]);
    Ok(())
}

// upstream=t5541
#[test]
fn smart_push_updates_two_branches_atomically() -> Result {
    compare_http_push(
        fixture("sha1")?.path(),
        false,
        false,
        &["push", "--atomic", "origin", "main", "main:review"],
    )
}

// upstream=t5542
#[test]
fn shallow_sender_advances_complete_http_receiver() -> Result {
    let source = fixture("sha1")?;
    commit(source.path(), "second")?;
    compare_http_push(source.path(), true, false, &["push", "origin", "main"])
}

// upstream=t5545
#[test]
fn push_option_precedence_and_capability_check() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    let p = Pair::clones(root, ".", &[])?;
    for work in [&p.control, &p.ours] {
        git(work, &["init", "--bare", "sink.git"])?;
    }
    p.both(&["config", "push.pushOption", "review"])?;
    p.check(&["push", "sink.git", "main"], false)?;
    assert!(refs(&p.ours.join("sink.git"))?.is_empty());
    p.check(
        &["-c", "push.pushOption=", "push", "sink.git", "main"],
        true,
    )?;
    p.both(&[
        "-C",
        "sink.git",
        "config",
        "receive.advertisePushOptions",
        "true",
    ])?;
    p.check(
        &[
            "push",
            "-o",
            "one",
            "--push-option=two",
            "sink.git",
            "main:review",
        ],
        true,
    )?;
    assert_eq!(
        refs(&p.ours.join("sink.git"))?,
        refs(&p.control.join("sink.git"))?
    );
    Ok(())
}

// upstream=t5547
#[test]
fn rejected_receive_leaves_new_objects_out_of_the_store() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    let server = smart(root)?;
    let bare = root.join("server.git");
    git(&bare, &["config", "receive.hideRefs", "refs/heads/private"])?;
    let before = refs(&bare)?;
    commit(root, "rejected")?;
    let id = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
    let args = ["push", &server.url, "main:private"];
    let expected = git_command(root).args(args).output()?;
    assert_eq!(expected.status.code(), Some(1));
    assert_eq!(rgit(root, &args)?.status.code(), expected.status.code());
    assert_eq!(refs(&bare)?, before);
    server.finish();
    // Ref-level rejection can happen after migration. An unpack failure must
    // keep objects private, so send a truncated stream to our native receiver.
    git(root, &["init", "--bare", "empty.git"])?;
    let pack = git(root, &["pack-objects", "--stdout", "--all"])?.stdout;
    let line = format!(
        "{} {} refs/heads/main\0report-status\n",
        "0".repeat(40),
        id.trim()
    );
    let mut request = format!("{:04x}{line}0000", line.len() + 4).into_bytes();
    request.extend_from_slice(&pack[..pack.len() - 5]);
    let mut child = command(root)
        .args(["receive-pack", "--stateless-rpc", "empty.git"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing stdin")?
        .write_all(&request)?;
    let out = child.wait_with_output()?;
    assert!(
        !out.status.success() || String::from_utf8_lossy(&out.stdout).contains("unpack error"),
        "{out:?}"
    );
    let empty = root.join("empty.git");
    assert!(refs(&empty)?.is_empty());
    assert!(
        !git_command(&empty)
            .args(["cat-file", "-e", id.trim()])
            .status()?
            .success()
    );
    Ok(())
}

// upstream=t5549
#[test]
fn http_push_succeeds_without_a_hidden_tip() -> Result {
    compare_http_push(
        fixture("sha1")?.path(),
        false,
        true,
        &[
            "-c",
            "protocol.version=2",
            "-c",
            "push.negotiate=true",
            "push",
            "origin",
            "main",
        ],
    )
}

// Capture a legacy request using a real C Git advertisement. Stop at the
// request boundary, then fetch the same tip from a complete HTTP service.
fn negotiation(algorithm: &str, offers_tip: bool) -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    let p = Pair::clones(root, ".", &[])?;
    let old = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
    commit(root, "next")?;
    let new = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
    p.both(&["config", "fetch.negotiationAlgorithm", algorithm])?;
    let mut ad = b"001e# service=git-upload-pack\n0000".to_vec();
    ad.extend(git(root, &["upload-pack", "--advertise-refs", "."])?.stdout);
    let (out, requests) = exchange(
        "200 OK",
        "application/x-git-upload-pack-advertisement",
        &ad,
        |url| {
            git(&p.ours, &["remote", "set-url", "origin", url])?;
            rgit(&p.ours, &["fetch", "origin"])
        },
    )?;
    assert!(!out.status.success());
    let request = String::from_utf8_lossy(requests.last().ok_or("missing request")?);
    assert!(
        request.starts_with("POST ") && request.contains(&format!("want {}", new.trim())),
        "{request}"
    );
    assert_eq!(
        request.contains(&format!("have {}", old.trim())),
        offers_tip,
        "{request}"
    );
    if !offers_tip {
        assert!(!request.contains("have "));
    }
    assert_eq!(refs(&p.control)?, refs(&p.ours)?);
    let server = smart(root)?;
    p.both(&["remote", "set-url", "origin", &server.url])?;
    p.check(&["fetch", "origin"], true)?;
    git(&p.ours, &["fsck", "--strict"])?;
    server.finish();
    Ok(())
}

// upstream=t5552
#[test]
fn skipping_offers_prior_tracking_tip() -> Result {
    negotiation("skipping", true)
}

// upstream=t5553
#[test]
fn fetch_and_pull_set_only_the_current_branch_upstream() -> Result {
    let source = fixture("sha1")?;
    let p = Pair::clones(source.path(), ".", &[])?;
    p.both(&["config", "user.name", "Test"])?;
    p.both(&["config", "user.email", "test@example.invalid"])?;
    p.both(&["branch", "--unset-upstream"])?;
    for args in [
        &["fetch", "--set-upstream", "origin", "main", "other"][..],
        &["fetch", "--set-upstream", "origin", "other"],
        &["pull", "--no-rebase", "--set-upstream", "origin", "main"],
    ] {
        p.check(args, true)?;
        let read = |work: &Path| {
            git_command(work)
                .args(["config", "--get-regexp", "^branch[.]"])
                .output()
        };
        assert_eq!(read(&p.ours)?.stdout, read(&p.control)?.stdout);
    }
    p.both(&["checkout", "--detach"])?;
    p.check(&["fetch", "--set-upstream", "origin", "other"], true)?;
    assert_eq!(
        git(&p.ours, &["config", "branch.main.merge"])?.stdout,
        b"refs/heads/main\n"
    );
    Ok(())
}

// upstream=t5554
#[test]
fn noop_sends_wants_without_haves() -> Result {
    negotiation("noop", false)
}

// upstream=t5555
#[test]
fn http_info_refs_matches_advertise_refs_for_both_services() -> Result {
    let source = fixture("sha1")?;
    for service in ["upload-pack", "receive-pack"] {
        for ours in [false, true] {
            let run = |flag: &str| {
                let mut cmd = if ours {
                    command(source.path())
                } else {
                    git_command(source.path())
                };
                cmd.args([service, flag, "."]).output()
            };
            let ad = run("--advertise-refs")?;
            let http = run("--http-backend-info-refs")?;
            assert!(
                ad.status.success() && http.status.success(),
                "{service} {http:?}"
            );
            assert!(!ad.stdout.is_empty());
            assert_eq!(ad.stdout, http.stdout);
            assert_eq!(ad.stderr, http.stderr);
        }
    }
    Ok(())
}

// upstream=t5557
#[test]
fn http_get_helper_is_refused_before_dispatch() -> Result {
    let source = fixture("sha1")?;
    for helper in ["remote-http", "remote-https"] {
        refused(
            command(source.path())
                .env("PATH", source.path())
                .args([helper, "origin"])
                .output()?,
            "unsupported",
        );
    }
    assert!(!source.path().join("origin").exists());
    Ok(())
}

// upstream=t5558
#[test]
fn bundle_uri_requires_https_before_destination_creation() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    git(root, &["bundle", "create", "seed.bundle", "--all"])?;
    git(root, &["bundle", "verify", "seed.bundle"])?;
    for uri in ["seed.bundle", "http://127.0.0.1:1/seed.bundle"] {
        refused(
            rgit(root, &["clone", &format!("--bundle-uri={uri}"), ".", "out"])?,
            "bundle URI",
        );
        assert!(!root.join("out").exists());
    }
    Ok(())
}

// upstream=t5560
#[test]
fn cgi_without_server_context_never_falls_through_to_a_plugin() -> Result {
    let source = fixture("sha1")?;
    let out = command(source.path())
        .env_remove("REQUEST_METHOD")
        .env("PATH", source.path())
        .arg("http-backend")
        .output()?;
    assert!(out.stdout.is_empty());
    refused(out, "No REQUEST_METHOD");
    Ok(())
}

// upstream=t5564
#[test]
fn proxy_override_is_refused_before_discovery() -> Result {
    let source = fixture("sha1")?;
    let (out, requests) = exchange("403 Forbidden", "text/plain", b"", |url| {
        rgit(
            source.path(),
            &["-c", &format!("http.proxy={url}"), "clone", url, "out"],
        )
    })?;
    refused(out, "NetworkOverride");
    assert!(requests.is_empty());
    assert!(!source.path().join("out").exists());
    Ok(())
}

// upstream=t5566
#[test]
fn push_group_updates_each_named_receiver() -> Result {
    let source = fixture("sha1")?;
    let p = Pair::clones(source.path(), ".", &[])?;
    for remote in ["east", "west"] {
        let path = format!("{remote}.git");
        p.both(&["init", "--bare", &path])?;
        p.both(&["remote", "add", remote, &path])?;
    }
    p.both(&["config", "remotes.publish", "east west"])?;
    refused(
        rgit(&p.ours, &["push", "--atomic", "publish", "main:review"])?,
        "single remote",
    );
    for remote in ["east", "west"] {
        assert!(refs(&p.ours.join(format!("{remote}.git")))?.is_empty());
        // Older Git versions have no group syntax. Apply the same refspec
        // independently to every member as the reference operation.
        git(&p.control, &["push", remote, "main:review"])?;
    }
    ok(&p.ours, &["push", "publish", "main:review"])?;
    assert_eq!(refs(&p.ours)?, refs(&p.control)?);
    for remote in ["east.git", "west.git"] {
        assert_eq!(refs(&p.ours.join(remote))?, refs(&p.control.join(remote))?);
        assert_eq!(
            git(&p.ours.join(remote), &["rev-parse", "review"])?.stdout,
            git(source.path(), &["rev-parse", "main"])?.stdout
        );
    }
    Ok(())
}

// upstream=t5567
#[test]
fn simultaneous_native_discovery_ignores_external_exec_path() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    let expected = git(root, &["ls-remote", "."])?.stdout;
    let mut children = Vec::new();
    for name in ["first", "second"] {
        let dir = root.join(name);
        fs::create_dir(&dir)?;
        children.push(
            command(&dir)
                .env("GIT_EXEC_PATH", &dir)
                .env("PATH", &dir)
                .args(["ls-remote", ".."])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()?,
        );
    }
    for child in children {
        let out = child.wait_with_output()?;
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, expected);
        assert!(out.stderr.is_empty());
    }
    Ok(())
}

// upstream=t5574
#[test]
fn porcelain_reports_prunes_fast_forwards_and_creations() -> Result {
    for hash in ["sha1", "sha256"] {
        let source = fixture(hash)?;
        let root = source.path();
        let p = Pair::clones(root, ".", &[])?;
        git(root, &["branch", "-D", "other"])?;
        commit(root, "advance")?;
        git(root, &["branch", "topic"])?;
        let preview = ["fetch", "--porcelain", "--prune", "--dry-run", "origin"];
        let (expected, actual) = p.check(&preview, true)?;
        assert_eq!(actual.stdout, expected.stdout);
        assert!(!p.ours.join(".git/FETCH_HEAD").exists());
        let args = ["fetch", "--porcelain", "--prune", "origin"];
        let (expected, actual) = p.check(&args, true)?;
        assert_eq!(actual.stdout, expected.stdout);
        assert_eq!(p.check(&args, true)?.1.stdout, b"");
    }
    Ok(())
}

// upstream=t5581
#[test]
fn verbose_environment_does_not_enable_curl_tracing() -> Result {
    let source = fixture("sha1")?;
    let server = smart(source.path())?;
    let out = command(source.path())
        .env("GIT_CURL_VERBOSE", "1")
        .args(["clone", "--quiet", &server.url, "client"])
        .output()?;
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    assert_eq!(
        git(&source.path().join("client"), &["rev-parse", "HEAD"])?.stdout,
        git(source.path(), &["rev-parse", "HEAD"])?.stdout
    );
    server.finish();
    Ok(())
}

// upstream=t5582
#[test]
fn explicit_prune_respects_negative_source_and_destination_namespace() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    let p = Pair::clones(root, ".", &[])?;
    for name in ["keep", "drop", "outside"] {
        p.both(&["update-ref", &format!("refs/remotes/cache/{name}"), "HEAD"])?;
    }
    p.check(
        &[
            "fetch",
            "--prune",
            "..",
            "+refs/heads/*:refs/remotes/cache/*",
            "^refs/heads/keep",
            "^refs/heads/out*",
        ],
        true,
    )?;
    assert_eq!(
        git(
            &p.ours,
            &[
                "for-each-ref",
                "--format=%(refname:strip=3)",
                "refs/remotes/cache"
            ]
        )?
        .stdout,
        b"keep\nmain\nother\noutside\n"
    );
    Ok(())
}

#[test]
fn negative_fetch_matches_full_names_and_rejects_object_ids() -> Result {
    for hash in ["sha1", "sha256"] {
        let source = fixture(hash)?;
        let p = Pair::clones(source.path(), ".", &[])?;
        for negative in ["^main", "^m*", "^refs/heads/main", "^refs/heads/m*"] {
            p.check(&["fetch", "..", "main", negative], true)?;
            assert_eq!(
                fs::read(p.ours.join(".git/FETCH_HEAD"))?,
                fs::read(p.control.join(".git/FETCH_HEAD"))?,
                "{negative}"
            );
        }
        let id = String::from_utf8(git(source.path(), &["rev-parse", "HEAD"])?.stdout)?;
        p.check(&["fetch", "..", "main", &format!("^{}", id.trim())], false)?;
    }
    Ok(())
}

// upstream=t5583
#[test]
fn branches_alias_pushes_only_heads_and_rejects_conflicts() -> Result {
    let source = fixture("sha1")?;
    let p = Pair::clones(source.path(), ".", &[])?;
    p.both(&["branch", "topic"])?;
    p.both(&["init", "--bare", "sink.git"])?;
    for flag in ["--tags", "--delete", "--mirror"] {
        let expected = git_command(&p.control)
            .args(["push", "--all", flag, "sink.git"])
            .output()?;
        assert!(!expected.status.success());
        let actual = rgit(&p.ours, &["push", "--branches", flag, "sink.git"])?;
        assert_eq!(actual.status.code(), expected.status.code(), "{actual:?}");
        assert!(refs(&p.ours.join("sink.git"))?.is_empty());
    }
    git(&p.control, &["push", "--all", "sink.git"])?;
    ok(&p.ours, &["push", "--branches", "sink.git"])?;
    assert_eq!(
        refs(&p.ours.join("sink.git"))?,
        refs(&p.control.join("sink.git"))?
    );
    Ok(())
}

// upstream=t5584
#[test]
fn zero_retries_stops_after_first_rate_limit() -> Result {
    let source = fixture("sha1")?;
    let (out, requests) = exchange(
        "429 Too Many Requests\r\nRetry-After: 1",
        "text/plain",
        b"slow down",
        |url| {
            rgit(
                source.path(),
                &["-c", "http.maxRetries=0", "ls-remote", url],
            )
        },
    )?;
    refused(out, "HTTP 429");
    assert_eq!(requests.len(), 1);
    Ok(())
}

// upstream=t5600
#[test]
fn clone_failure_preserves_empty_destination_and_removes_new_one() -> Result {
    let source = fixture("sha1")?;
    let root = source.path();
    for existing in [false, true] {
        if existing {
            fs::create_dir(root.join("out"))?;
        }
        let args = ["clone", "--branch", "missing", ".", "out"];
        let expected = git_command(root).args(args).output()?;
        assert!(!expected.status.success());
        assert_eq!(root.join("out").exists(), existing);
        let actual = rgit(root, &args)?;
        assert_eq!(actual.status.code(), expected.status.code(), "{actual:?}");
        assert_eq!(root.join("out").exists(), existing);
        if existing {
            assert_eq!(fs::read_dir(root.join("out"))?.count(), 0);
        }
    }
    Ok(())
}

// upstream=t5602
#[test]
fn local_clone_refuses_remote_executable_override() -> Result {
    let source = fixture("sha1")?;
    refused(
        rgit(
            source.path(),
            &["clone", "--no-local", "-u", "custom-upload", ".", "out"],
        )?,
        "require SSH",
    );
    assert!(!source.path().join("out").exists());
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn interrupted_upstream_edit_keeps_old_config_until_retry() -> Result {
    use crate::lifecycle_support::crash::{expect_abort, with_failpoint};
    let source = fixture("sha1")?;
    let root = source.path();
    git(root, &["clone", ".", "client"])?;
    let work = root.join("client");
    let old = fs::read(work.join(".git/config"))?;
    let args = ["fetch", "--set-upstream", "origin", "other"];
    let mut cmd = command(&work);
    with_failpoint(&mut cmd, "config.before-publish");
    expect_abort(&cmd.args(args).output()?, "config.before-publish")?;
    assert_eq!(fs::read(work.join(".git/config"))?, old);
    let lock = work.join(".git/config.lock");
    let staged = fs::read(&lock)?;
    assert_ne!(staged, old);
    assert!(!rgit(&work, &args)?.status.success());
    assert_eq!(fs::read(&lock)?, staged);
    fs::remove_file(lock)?;
    fs::remove_file(work.join(".git/HEAD.lock"))?;
    ok(&work, &args)?;
    assert_eq!(fs::read(work.join(".git/config"))?, staged);
    assert_eq!(
        git(&work, &["config", "branch.main.merge"])?.stdout,
        b"refs/heads/other\n"
    );
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn upstream_edit_preserves_mapped_config_bytes_on_apfs() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for phase in ["live", "final-unmap"] {
        let source = fixture("sha1")?;
        let root = source.path();
        git(root, &["clone", ".", "client"])?;
        let work = root.join("client");
        git(&work, &["config", "sample.identity", "preserve"])?;
        let config = work.join(".git/config");
        let expected = fs::read(&config)?;
        // The APFS harness toggles every low bit through the mapping.
        fs::write(
            &config,
            expected.iter().map(|byte| byte ^ 1).collect::<Vec<_>>(),
        )?;
        fs::hard_link(&config, work.join("mapped"))?;
        let out = Command::new("python3")
            .arg("-I")
            .arg(&helper)
            .arg(&work)
            .args([phase, "::command::", env!("CARGO_BIN_EXE_rgit"), "-C"])
            .arg(&work)
            .args(["fetch", "--set-upstream", "origin", "other"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
            .output()?;
        assert!(out.status.success(), "{out:?}");
        let report = String::from_utf8(out.stdout)?;
        eprintln!("{report}");
        if report.contains("STATUS SKIP") {
            continue;
        }
        assert!(
            report.contains("STATUS PASS") && report.contains("RESULT 0 "),
            "{report}"
        );
        assert_eq!(fs::read(work.join("mapped"))?, expected);
        assert_eq!(
            git(&work, &["config", "sample.identity"])?.stdout,
            b"preserve\n"
        );
        assert_eq!(
            git(&work, &["config", "branch.main.merge"])?.stdout,
            b"refs/heads/other\n"
        );
    }
    Ok(())
}
