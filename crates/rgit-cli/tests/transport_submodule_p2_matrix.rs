//! PWR-705. Suite IDs identify coverage areas. Fixtures and observations
//! come from public CLI behavior, with no external hosts or shared writes.
use crate::support::{Result, fixture, git, git_command, rgit, same};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Output,
};

const ALLOW: &str = "protocol.file.allow=always";

fn command(root: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS");
    cmd
}

fn run(root: &Path, args: &[&str]) -> Result<Output> {
    let actual = rgit(root, args)?;
    assert!(actual.status.success(), "{args:?}: {actual:?}");
    Ok(actual)
}

fn advance(root: &Path, message: &str) -> Result {
    fs::write(root.join("step"), format!("{message}\n"))?;
    git(root, &["add", "step"])?;
    git(root, &["commit", "-m", message])?;
    Ok(())
}

struct Pair {
    control: PathBuf,
    native: PathBuf,
}

impl Pair {
    fn new(root: &Path) -> Result<Self> {
        let pair = Self {
            control: root.join("control"),
            native: root.join("native"),
        };
        for dir in [&pair.control, &pair.native] {
            fs::create_dir(dir)?;
        }
        Ok(pair)
    }

    fn both(&self, args: &[&str]) -> Result {
        for dir in [&self.control, &self.native] {
            git(dir, args)?;
        }
        Ok(())
    }

    fn check(&self, args: &[&str], success: bool) -> Result {
        let expected = git_command(&self.control).args(args).output()?;
        let actual = rgit(&self.native, args)?;
        assert_eq!(expected.status.success(), success, "{args:?} {expected:?}");
        assert_eq!(
            actual.status.code(),
            expected.status.code(),
            "{args:?} {actual:?}"
        );
        Ok(())
    }

    fn compare(&self, path: &str, args: &[&str]) -> Result {
        let read = |dir: &Path| -> Result<_> { Ok(git(&dir.join(path), args)?.stdout) };
        assert_eq!(read(&self.native)?, read(&self.control)?, "{path} {args:?}");
        Ok(())
    }

    fn refs(&self, path: &str) -> Result {
        self.compare(
            path,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname) %(symref)",
            ],
        )
    }

    fn fetch_head(&self) -> Result {
        let read = |dir: &Path| {
            fs::read_to_string(dir.join(".git/FETCH_HEAD")).map(|s| s.replace('\\', "/"))
        };
        assert_eq!(read(&self.native)?, read(&self.control)?);
        Ok(())
    }
}

// upstream=t0450
#[test]
fn help_advertises_the_transport_switches() -> Result {
    let tmp = fixture("sha1")?;
    for (command, flags) in [
        ("fetch", &["--multiple", "--all", "--append"][..]),
        (
            "clone",
            &["--single-branch", "--remote-submodules", "--depth"],
        ),
        ("push", &["--mirror", "--set-upstream", "--porcelain"]),
    ] {
        for output in [
            git_command(tmp.path()).args([command, "-h"]).output()?,
            rgit(tmp.path(), &[command, "-h"])?,
        ] {
            let help =
                String::from_utf8([output.stdout, output.stderr].concat())?.replace("[no-]", "");
            for flag in flags {
                assert!(help.contains(flag), "{command}: {flag} in {help}");
            }
        }
    }
    Ok(())
}

fn clients(root: &Path, hash: &str) -> Result<Pair> {
    let pair = Pair::new(root)?;
    let backend = if hash == "sha256" {
        "reftable"
    } else {
        "files"
    };
    pair.both(&[
        "init",
        "-b",
        "main",
        "--object-format",
        hash,
        "--ref-format",
        backend,
    ])?;
    for name in ["left", "right", "unused"] {
        pair.both(&["remote", "add", name, ".."])?;
        pair.both(&[
            "config",
            &format!("remote.{name}.followRemoteHEAD"),
            "never",
        ])?;
    }
    pair.both(&["config", "remotes.twice", "right left"])?;
    pair.both(&["config", "remote.unused.skipDefaultUpdate", "true"])?;
    Ok(pair)
}

// upstream=t5506
#[test]
fn remote_groups_expand_in_order_and_default_update_honors_selection() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = fixture(hash)?;
        let pair = clients(tmp.path(), hash)?;
        pair.check(&["fetch", "twice", "main"], false)?;
        pair.check(&["fetch", "twice"], true)?;
        pair.refs(".")?;
        pair.fetch_head()?;
        advance(tmp.path(), "default group")?;
        pair.both(&["config", "remotes.default", "right"])?;
        pair.check(&["remote", "update"], true)?;
        pair.refs(".")?;
        pair.fetch_head()?;
        pair.check(&["fetch", "--all"], true)?;
        pair.refs(".")?;
        pair.fetch_head()?;
        assert!(!pair.native.join(".git/refs/remotes/unused").exists());
    }
    Ok(())
}

// upstream=t5514
#[test]
fn multiple_fetch_preflights_names_and_appends_only_requested_heads() -> Result {
    let tmp = fixture("sha1")?;
    let pair = clients(tmp.path(), "sha1")?;
    pair.check(&["fetch", "--multiple", "left", "unknown"], false)?;
    pair.refs(".")?;
    assert!(!pair.native.join(".git/FETCH_HEAD").exists());
    pair.check(
        &["fetch", "--multiple", "--no-tags", "twice", "right"],
        true,
    )?;
    pair.fetch_head()?;
    pair.refs(".")?;
    advance(tmp.path(), "another")?;
    for flag in ["--dry-run", "--no-write-fetch-head", "--append"] {
        pair.check(&["fetch", flag, "--multiple", "left", "right"], true)?;
        pair.fetch_head()?;
        pair.refs(".")?;
    }
    Ok(())
}

// upstream=t5509
#[test]
fn namespaced_push_and_fetch_leave_sibling_refs_alone() -> Result {
    let tmp = fixture("sha1")?;
    let pair = Pair::new(tmp.path())?;
    pair.both(&["clone", "..", "source"])?;
    pair.both(&["init", "--bare", "sink.git"])?;
    for ns in ["blue", "red"] {
        let mapping = format!("main:refs/namespaces/{ns}/refs/heads/main");
        pair.check(&["-C", "source", "push", "../sink.git", &mapping], true)?;
    }
    pair.check(
        &[
            "-C",
            "source",
            "push",
            "../sink.git",
            ":refs/namespaces/red/refs/heads/main",
        ],
        true,
    )?;
    pair.refs("sink.git")?;
    pair.both(&["init", "reader"])?;
    pair.check(
        &[
            "-C",
            "reader",
            "fetch",
            "../sink.git",
            "refs/namespaces/blue/refs/heads/*:refs/remotes/blue/*",
        ],
        true,
    )?;
    pair.refs("reader")?;
    pair.compare("reader", &["rev-parse", "blue/main"])?;
    Ok(())
}

// upstream=t5517
#[test]
fn mirror_forces_updates_prunes_stale_names_and_preserves_head() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = fixture(hash)?;
        advance(tmp.path(), "newer")?;
        let pair = Pair::new(tmp.path())?;
        pair.both(&["clone", "..", "regular"])?;
        pair.both(&["init", "--bare", "--object-format", hash, "second.git"])?;
        pair.both(&["-C", "regular", "remote", "add", "out", "../second.git"])?;
        pair.check(&["-C", "regular", "push", "--mirror", "out"], true)?;
        pair.refs("regular")?;
        pair.refs("second.git")?;
        pair.both(&["clone", "--mirror", "..", "source.git"])?;
        pair.both(&["clone", "--bare", "..", "sink.git"])?;
        pair.both(&["-C", "sink.git", "branch", "stale"])?;
        pair.both(&["-C", "source.git", "update-ref", "refs/heads/main", "HEAD^"])?;
        pair.both(&[
            "-C",
            "source.git",
            "update-ref",
            "refs/notes/custom",
            "HEAD",
        ])?;
        pair.both(&[
            "-C",
            "source.git",
            "remote",
            "set-url",
            "origin",
            "../sink.git",
        ])?;
        pair.check(
            &["-C", "source.git", "push", "--mirror", "origin", "main"],
            false,
        )?;
        pair.check(
            &[
                "-C",
                "source.git",
                "push",
                "--mirror",
                "--dry-run",
                "origin",
            ],
            true,
        )?;
        pair.refs("sink.git")?;
        pair.check(&["-C", "source.git", "push", "--mirror", "origin"], true)?;
        pair.refs("sink.git")?;
        pair.compare("sink.git", &["symbolic-ref", "HEAD"])?;
        pair.both(&["-C", "source.git", "tag", "extra"])?;
        pair.check(&["-C", "source.git", "push", "origin"], true)?;
        pair.refs("sink.git")?;
        git(&pair.native.join("sink.git"), &["fsck", "--strict"])?;
    }
    Ok(())
}

// upstream=t5519
#[test]
fn push_from_borrowed_packed_history_is_self_contained() -> Result {
    let tmp = fixture("sha256")?;
    git(tmp.path(), &["gc"])?;
    let pair = Pair::new(tmp.path())?;
    pair.both(&["clone", "--shared", "..", "work"])?;
    pair.both(&["init", "--object-format=sha256", "--bare", "sink.git"])?;
    for dir in [&pair.control, &pair.native] {
        advance(&dir.join("work"), "owned")?;
    }
    pair.check(&["-C", "work", "push", "../sink.git", "HEAD:main"], true)?;
    pair.refs("sink.git")?;
    for dir in [&pair.control, &pair.native] {
        let sink = dir.join("sink.git");
        assert!(!sink.join("objects/info/alternates").exists());
        git(&sink, &["fsck", "--strict"])?;
        git(&sink, &["cat-file", "-e", "main^:file.txt"])?;
    }
    Ok(())
}

// upstream=t5521
#[test]
fn ff_only_pull_updates_branch_and_checkout_and_refuses_divergence() -> Result {
    let tmp = fixture("sha1")?;
    let pair = Pair::new(tmp.path())?;
    pair.both(&["clone", "..", "."])?;
    advance(tmp.path(), "remote change")?;
    let args = ["pull", "--ff-only", "--no-rebase", "origin", "main"];
    pair.check(&args, true)?;
    pair.refs(".")?;
    assert_eq!(fs::read(pair.native.join("step"))?, b"remote change\n");
    for dir in [&pair.control, &pair.native] {
        advance(dir, "local change")?;
    }
    advance(tmp.path(), "other change")?;
    pair.check(&args, false)?;
    pair.refs(".")?;
    assert_eq!(fs::read(pair.native.join("step"))?, b"local change\n");
    Ok(())
}

// upstream=t5523
#[test]
fn push_tracks_only_successful_branch_sources_including_head_and_up_to_date() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = fixture(hash)?;
        let pair = Pair::new(tmp.path())?;
        pair.both(&["clone", "..", "."])?;
        pair.both(&["init", "--bare", "--object-format", hash, "sink.git"])?;
        pair.both(&["remote", "add", "out", "sink.git"])?;
        pair.both(&["branch", "topic"])?;
        pair.check(&["push", "-u", "--dry-run", "out", "HEAD:deploy"], true)?;
        let tracking = ["config", "--get-regexp", r"^branch\..*\.(remote|merge)$"];
        pair.compare(".", &tracking)?;
        pair.check(&["push", "out", "topic:published"], true)?;
        pair.check(
            &["push", "-u", "out", "HEAD:deploy", "topic:published", "v1"],
            true,
        )?;
        for name in ["main", "topic"] {
            for key in ["remote", "merge"] {
                pair.compare(
                    ".",
                    &["config", "--get-all", &format!("branch.{name}.{key}")],
                )?;
            }
        }
        // An accepted sibling must not make a rejected branch track its destination.
        pair.both(&["branch", "rejected"])?;
        for root in [&pair.control, &pair.native] {
            advance(root, "advance destination")?;
        }
        pair.check(&["push", "out", "main:deploy"], true)?;
        pair.check(
            &["push", "-u", "out", "rejected:deploy", "topic:another"],
            false,
        )?;
        for dir in [&pair.native, &pair.control] {
            let rejected = git_command(dir)
                .args(["config", "--get", "branch.rejected.remote"])
                .output()?;
            assert_eq!(rejected.status.code(), Some(1));
        }
        pair.compare(".", &["config", "--get", "branch.topic.merge"])?;
        pair.refs("sink.git")?;
        pair.refs(".")?;
    }
    Ok(())
}

// upstream=t5409
#[test]
fn porcelain_rejection_is_plain_even_with_remote_color_enabled() -> Result {
    let tmp = fixture("sha1")?;
    advance(tmp.path(), "new tip")?;
    let pair = Pair::new(tmp.path())?;
    pair.both(&["clone", "--bare", "..", "sink.git"])?;
    pair.both(&["clone", "..", "src"])?;
    let args = [
        "-c",
        "color.remote=always",
        "-c",
        "color.ui=always",
        "-C",
        "src",
        "push",
        "--porcelain",
        "../sink.git",
        "HEAD^:main",
    ];
    let expected = git_command(&pair.control).args(args).output()?;
    let actual = rgit(&pair.native, &args)?;
    assert_eq!(expected.status.code(), Some(1));
    assert_eq!(actual.status.code(), expected.status.code(), "{actual:?}");
    assert_eq!(actual.stdout, expected.stdout);
    assert!(!actual.stdout.contains(&0x1b));
    pair.refs("sink.git")?;

    // Exercise actual remote rejection as well as the client-side check.
    let root = tmp.path();
    git(root, &["clone", "--bare", ".", "server.git"])?;
    let server_dir = root.join("server.git");
    git(&server_dir, &["config", "http.receivepack", "true"])?;
    git(&server_dir, &["config", "receive.denyDeletes", "true"])?;
    let server = crate::transport_http::Server::start(root, None, false)?;
    let args = [
        "-c",
        "color.remote=always",
        "push",
        "--porcelain",
        &server.url,
        ":other",
    ];
    let expected = git_command(root)
        .env("NO_PROXY", "127.0.0.1")
        .args(args)
        .output()?;
    let actual = rgit(root, &args)?;
    server.finish();
    assert_eq!(expected.status.code(), Some(1), "{expected:?}");
    assert_eq!(actual.status.code(), expected.status.code(), "{actual:?}");
    assert_eq!(actual.stdout, expected.stdout);
    assert!(!actual.stdout.contains(&0x1b));
    git(&server_dir, &["rev-parse", "--verify", "refs/heads/other"])?;
    Ok(())
}

// upstream=t5563
#[test]
fn anonymous_http_challenge_fails_without_creating_checkout() -> Result {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        time::Duration,
    };
    let tmp = fixture("sha1")?;
    let pair = Pair::new(tmp.path())?;
    for native in [false, true] {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let url = format!("http://{}/private.git", listener.local_addr()?);
        listener.set_nonblocking(true)?;
        let worker = std::thread::spawn(move || -> std::io::Result<_> {
            let start = std::time::Instant::now();
            let mut socket = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            && start.elapsed() < Duration::from_secs(10) =>
                    {
                        std::thread::sleep(Duration::from_millis(5))
                    }
                    Err(e) => return Err(e),
                }
            };
            socket.set_nonblocking(false)?;
            socket.set_read_timeout(Some(Duration::from_secs(5)))?;
            let mut request = Vec::new();
            let mut buf = [0; 1024];
            while request.len() < 16384 && !request.ends_with(b"\r\n\r\n") {
                let n = socket.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
            }
            socket.write_all(b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"demo\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
            Ok(request)
        });
        let dir = if native { &pair.native } else { &pair.control };
        let mut cmd = if native {
            command(dir)
        } else {
            git_command(dir)
        };
        let out = cmd
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("GIT_ASKPASS")
            .env_remove("SSH_ASKPASS")
            .env("NO_PROXY", "127.0.0.1")
            .args(["clone", &url, "copy"])
            .output()?;
        let request = String::from_utf8(worker.join().map_err(|_| "HTTP fixture panicked")??)?
            .to_ascii_lowercase();
        assert!(
            request.starts_with("get /private.git/info/refs?service=git-upload-pack "),
            "{request}"
        );
        assert!(!request.contains("authorization:"));
        assert_eq!(out.status.code(), Some(128), "{out:?}");
        assert!(!dir.join("copy").exists());
    }
    Ok(())
}

// upstream=t5580
// upstream=t9904
#[test]
fn unc_and_encoded_urls_keep_their_spelling_through_rewrites() -> Result {
    let tmp = fixture("sha1")?;
    for url in [
        "//server/share/a%20b.git",
        "//server/share/path with spaces.git",
        "ssh://git@host:22/a%23b",
        "https://[::1]:8443/git/p%2Fq/",
    ] {
        same(tmp.path(), &["ls-remote", "--get-url", url])?;
    }
    git(
        tmp.path(),
        &["config", "url.https://example.invalid/.insteadOf", "team:"],
    )?;
    git(
        tmp.path(),
        &[
            "config",
            "url.https://example.invalid/review/.insteadOf",
            "team:review/",
        ],
    )?;
    same(tmp.path(), &["ls-remote", "--get-url", "team:review/a%2Fb"])?;
    let url = crate::transport_local::file_url(tmp.path())?;
    same(tmp.path(), &["ls-remote", "--refs", &url])?;
    for out in [
        git_command(tmp.path())
            .env("GIT_ALLOW_PROTOCOL", "https")
            .args(["ls-remote", &url])
            .output()?,
        rgit(
            tmp.path(),
            &["-c", "protocol.file.allow=never", "ls-remote", &url],
        )?,
    ] {
        assert_eq!(out.status.code(), Some(128), "{out:?}");
        assert!(out.stdout.is_empty());
    }
    Ok(())
}

// upstream=t5603
#[test]
fn implicit_directory_distinguishes_dot_git_bundles_and_repositories() -> Result {
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    git(root, &["bundle", "create", "space name.bundle", "--all"])?;
    git(root, &["clone", "--bare", ".", "project.bundle"])?;
    git(root, &["clone", ".", "project"])?;
    let pair = Pair::new(root)?;
    for (source, name) in [
        ("../space name.bundle", "space name"),
        ("../project/.git/", "project"),
        ("../project.bundle", "project.bundle"),
    ] {
        pair.check(&["clone", source], true)?;
        pair.compare(name, &["rev-parse", "HEAD"])?;
        pair.compare(name, &["ls-files", "--stage"])?;
    }
    pair.check(&["clone", "--bare", "../space name.bundle"], true)?;
    pair.refs("space name.git")
}

// upstream=t5608
// An uncompressed pack with distinct blobs crosses the signed 32-bit offset
// boundary without requiring a single multi-gigabyte allocation.
fn packed_clone(count: u32, size: u64) -> Result {
    use std::io::Write;
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    for n in 0..count {
        let mut file = fs::File::create(root.join(format!("data-{n}")))?;
        file.write_all(&n.to_le_bytes())?;
        file.set_len(size)?;
    }
    git(root, &["-c", "core.compression=0", "add", "--", "data-*"])?;
    git(root, &["commit", "-m", "packed files"])?;
    git(
        root,
        &[
            "-c",
            "pack.compression=0",
            "-c",
            "pack.threads=1",
            "repack",
            "-adf",
            "--window=0",
        ],
    )?;
    let mut largest = 0;
    for file in fs::read_dir(root.join(".git/objects/pack"))? {
        let file = file?;
        if file.path().extension().is_some_and(|e| e == "pack") {
            largest = largest.max(file.metadata()?.len());
        }
    }
    assert!(largest >= u64::from(count) * size);
    let pair = Pair::new(root)?;
    pair.check(&["clone", "--no-checkout", "..", "copy"], true)?;
    pair.refs("copy")?;
    pair.compare("copy", &["ls-tree", "-rl", "HEAD"])?;
    git(&pair.native.join("copy"), &["fsck", "--strict"])?;
    Ok(())
}

#[test]
fn packed_clone_preserves_blob_sizes_and_history() -> Result {
    packed_clone(5, 1024 * 1024 + 1)
}

#[test]
#[ignore = "requires several GiB of temporary space for the 2 GiB pack"]
fn packed_clone_crosses_two_gib() -> Result {
    packed_clone(33, 64 * 1024 * 1024)
}

// upstream=t5609
// upstream=t5612
#[test]
fn single_selection_keeps_exact_branch_or_tag_refspec_across_fetch() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = fixture(hash)?;
        advance(tmp.path(), "next")?;
        let pair = Pair::new(tmp.path())?;
        let url = crate::transport_local::file_url(tmp.path())?;
        pair.check(&["clone", "--branch", "absent", &url, "bad"], false)?;
        assert!(!pair.native.join("bad").exists());
        for (name, reference) in [("branch", "other"), ("tag", "v1")] {
            pair.check(
                &[
                    "clone",
                    "--single-branch",
                    "--branch",
                    reference,
                    &url,
                    name,
                ],
                true,
            )?;
            pair.compare(name, &["config", "--get-all", "remote.origin.fetch"])?;
            pair.compare(name, &["rev-parse", "HEAD"])?;
            pair.refs(name)?;
        }
        pair.check(&["clone", "--depth=1", &url, "cut"], true)?;
        assert_eq!(
            fs::read(pair.control.join("cut/.git/shallow"))?,
            fs::read(pair.native.join("cut/.git/shallow"))?
        );
        pair.check(&["-C", "cut", "fetch", "--unshallow"], true)?;
        assert!(!pair.native.join("cut/.git/shallow").exists());
        pair.compare("cut", &["rev-list", "HEAD"])?;
        git(tmp.path(), &["tag", "-f", "v1", "HEAD"])?;
        pair.check(&["-C", "tag", "fetch", "origin"], true)?;
        pair.refs("tag")?;
        pair.compare("tag", &["rev-parse", "HEAD"])?;
    }
    Ok(())
}

fn superproject(root: &Path, hash: &str) -> Result<PathBuf> {
    for name in ["child", "parent"] {
        git(root, &["init", "--object-format", hash, "-b", "main", name])?;
        advance(&root.join(name), "start")?;
    }
    let parent = root.join("parent");
    git(
        &parent,
        &[
            "-c",
            ALLOW,
            "submodule",
            "add",
            "--name",
            "component",
            "../child",
            "deps/lib",
        ],
    )?;
    git(&parent, &["commit", "-m", "pinned"])?;
    Ok(parent)
}

// upstream=t5617
// upstream=t7427
#[test]
fn recursive_clone_follows_remote_branch_without_rewriting_the_pin() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = dunce::canonicalize(tmp.path())?;
        let parent = superproject(&root, hash)?;
        let child = root.join("child");
        git(&child, &["switch", "-c", "release"])?;
        advance(&child, "published")?;
        git(&child, &["switch", "main"])?;
        advance(&child, "different default")?;
        git(
            &parent,
            &["submodule", "set-branch", "-b", "release", "deps/lib"],
        )?;
        git(&parent, &["commit", "-am", "follow release"])?;
        let pair = Pair::new(&root)?;
        for (dir, flag, want) in [
            ("remote", "--remote-submodules", "published\n"),
            ("pin", "--no-remote-submodules", "start\n"),
        ] {
            pair.check(
                &[
                    "-c",
                    ALLOW,
                    "clone",
                    "--recurse-submodules",
                    flag,
                    "../parent",
                    dir,
                ],
                true,
            )?;
            let module = format!("{dir}/deps/lib");
            pair.compare(&module, &["rev-parse", "HEAD"])?;
            pair.compare(&module, &["rev-parse", "--show-object-format"])?;
            pair.compare(dir, &["ls-files", "--stage"])?;
            pair.compare(dir, &["status", "--porcelain=v2"])?;
            assert_eq!(
                fs::read_to_string(pair.native.join(module).join("step"))?,
                want
            );
        }
    }
    Ok(())
}

// upstream=t7401
#[test]
fn summary_distinguishes_worktree_index_and_head_with_limits() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let p = superproject(tmp.path(), hash)?;
        let child = p.join("deps/lib");
        advance(&child, "second")?;
        git(&p, &["add", "deps/lib"])?;
        advance(&child, "third")?;
        for args in [
            &["submodule", "summary", "--cached"][..],
            &["submodule", "summary", "--files"],
            &["submodule", "summary", "-n", "1", "HEAD", "--", "deps/lib"],
            &["submodule", "summary", "-n", "0"],
            &["submodule", "summary", "-n", "-1"],
        ] {
            same(&p, args)?;
        }
        git(&child, &["checkout", "--detach", "HEAD~2"])?;
        same(&p, &["submodule", "summary", "--files"])?;
    }
    Ok(())
}

// upstream=t7407
#[test]
fn foreach_exports_name_path_and_recorded_oid_and_skips_unpopulated_modules() -> Result {
    let tmp = tempfile::tempdir()?;
    let p = superproject(tmp.path(), "sha256")?;
    git(
        &p,
        &[
            "-c",
            ALLOW,
            "submodule",
            "add",
            "--name",
            "extra",
            "../child",
            "second",
        ],
    )?;
    git(&p, &["commit", "-m", "register both modules"])?;
    advance(&p.join("deps/lib"), "different checkout")?;
    let script = r#"echo "$name $sm_path $displaypath $sha1""#;
    // Git for Windows commonly exposes only cmd/ on PATH. Make its sh.exe
    // available to the existing foreach launcher in this child process.
    #[cfg(windows)]
    let shell_path = {
        let exec = String::from_utf8(git(&p, &["--exec-path"])?.stdout)?;
        let bin = Path::new(exec.trim())
            .ancestors()
            .map(|dir| dir.join("usr/bin"))
            .find(|dir| dir.join("sh.exe").is_file())
            .ok_or("Git for Windows shell missing")?;
        let path = std::env::var_os("PATH").unwrap_or_default();
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path)))?
    };
    let check = |args: &[&str], code| -> Result {
        let expected = git_command(&p).args(args).output()?;
        let mut child = command(&p);
        #[cfg(windows)]
        child.env("PATH", &shell_path);
        let actual = child.args(args).output()?;
        assert_eq!(expected.status.code(), Some(code));
        assert_eq!(actual.status.code(), expected.status.code(), "{actual:?}");
        assert_eq!(actual.stdout, expected.stdout);
        Ok(())
    };
    check(&["submodule", "foreach", "--recursive", script], 0)?;
    check(&["submodule", "--quiet", "foreach", script], 0)?;
    check(&["submodule", "foreach", "echo \"$name\"; exit 7"], 128)?;
    git(&p, &["submodule", "deinit", "--", "second"])?;
    check(&["submodule", "foreach", script], 0)
}

// upstream=t7411
// upstream=t7419
#[test]
fn set_branch_uses_configured_name_preserves_index_and_respects_local_overrides() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = dunce::canonicalize(tmp.path())?;
    superproject(&root, "sha1")?;
    let pair = Pair::new(&root)?;
    pair.both(&[
        "-c",
        ALLOW,
        "clone",
        "--recurse-submodules",
        "../parent",
        ".",
    ])?;
    pair.both(&["config", "submodule.component.branch", "main"])?;
    for value in ["topic/team", "."] {
        pair.check(
            &["submodule", "set-branch", "--branch", value, "deps/lib"],
            true,
        )?;
        pair.compare(
            ".",
            &[
                "config",
                "-f",
                ".gitmodules",
                "--get",
                "submodule.component.branch",
            ],
        )?;
        pair.compare(".", &["config", "--get", "submodule.component.branch"])?;
        pair.compare(".", &["ls-files", "--stage"])?;
    }
    pair.check(&["submodule", "set-branch", "--default", "deps/lib"], true)?;
    pair.check(&["submodule", "set-branch", "--default", "deps/lib"], false)?;
    pair.compare(".", &["config", "-f", ".gitmodules", "--list"])?;
    pair.both(&["config", "submodule.component.active", "false"])?;
    same(&pair.native, &["submodule", "status"])?;
    pair.both(&["config", "submodule.component.active", "true"])?;
    same(&pair.native, &["submodule", "status"])?;
    Ok(())
}

// upstream=t7422
#[test]
fn quiet_cached_status_and_absorption_survive_deinit_and_reactivation() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = dunce::canonicalize(tmp.path())?;
        superproject(&root, hash)?;
        let pair = Pair::new(&root)?;
        pair.both(&["clone", "../parent", "."])?;
        pair.both(&["clone", "../child", "deps/lib"])?;
        pair.both(&["submodule", "init"])?;
        for _ in 0..2 {
            pair.check(&["submodule", "absorbgitdirs", "deps/lib"], true)?;
        }
        for dir in [&pair.control, &pair.native] {
            assert!(dir.join("deps/lib/.git").is_file());
            assert!(dir.join(".git/modules/component/HEAD").is_file());
            advance(&dir.join("deps/lib"), "different tip")?;
        }
        for args in [
            &["submodule", "--cached"][..],
            &["submodule", "--cached", "status"],
            &["submodule", "--quiet", "status"],
            &["submodule", "status", "--quiet", "--cached"],
            &["submodule", "status", "deps/lib"],
        ] {
            same(&pair.native, args)?;
        }
        for dir in [&pair.control, &pair.native] {
            fs::write(dir.join("deps/lib/step"), b"dirty\n")?;
        }
        pair.check(&["submodule", "deinit", "deps/lib"], false)?;
        assert_eq!(fs::read(pair.native.join("deps/lib/step"))?, b"dirty\n");
        pair.check(&["submodule", "deinit", "-f", "--all"], true)?;
        pair.compare(".", &["submodule", "status"])?;
        assert!(pair.native.join(".git/modules/component/HEAD").is_file());
        pair.check(&["-c", ALLOW, "submodule", "update", "--init"], true)?;
        pair.compare("deps/lib", &["rev-parse", "HEAD"])?;
        same(&pair.native, &["submodule", "status", "--recursive"])?;
        run(&pair.native, &["submodule", "--quiet", "sync"])?;
    }
    Ok(())
}

#[test]
fn interrupted_tracking_publication_keeps_old_config_and_retries_up_to_date() -> Result {
    let tmp = fixture("sha1")?;
    let root = tmp.path();
    git(root, &["init", "--bare", "sink.git"])?;
    git(root, &["remote", "add", "out", "sink.git"])?;
    let before = fs::read(root.join(".git/config"))?;
    let args = ["push", "-u", "out", "main:published"];
    let result = command(root)
        .env("RGIT_FAILPOINT", "config.before-publish")
        .args(args)
        .output()?;
    assert!(!result.status.success());
    assert_eq!(fs::read(root.join(".git/config"))?, before);
    assert_eq!(
        git(root, &["rev-parse", "HEAD"])?.stdout,
        git(&root.join("sink.git"), &["rev-parse", "published"])?.stdout
    );
    let lock = root.join(".git/config.lock");
    let pending = fs::read(&lock)?;
    assert!(!rgit(root, &args)?.status.success());
    assert_eq!(fs::read(&lock)?, pending);
    fs::remove_file(lock)?;
    run(root, &args)?;
    assert_eq!(
        git(root, &["rev-parse", "@{upstream}"])?.stdout,
        git(root, &["rev-parse", "HEAD"])?.stdout
    );
    Ok(())
}
