//! PWR-482 oracles: `FETCH_HEAD` records, fetch reflogs, `remote show`,
//! `set-head` and `set-branches`, extended `ls-remote` flags and the
//! read-only `git://` daemon transport. C Git runs only as an independent
//! fixture generator and comparison implementation.

#[allow(unused_imports)]
use crate::support;

use std::{
    fs,
    io::{BufReader, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use support::{Result, git, git_command};

const FORMATS: [(&str, &str); 4] = [
    ("sha1", "files"),
    ("sha1", "reftable"),
    ("sha256", "files"),
    ("sha256", "reftable"),
];

fn rgit_command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command
        .arg("-C")
        .arg(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_REFLOG_ACTION")
        .env_remove("GIT_ALLOW_PROTOCOL")
        .env_remove("GIT_PROTOCOL_FROM_USER")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid");
    command
}

fn rgit(root: &Path, args: &[&str]) -> Result<Output> {
    Ok(rgit_command(root).args(args).output()?)
}

fn ok(root: &Path, args: &[&str]) -> Result<Output> {
    let output = rgit(root, args)?;
    assert!(
        output.status.success(),
        "rgit {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn rev(root: &Path, name: &str) -> Result<String> {
    Ok(text(&git(root, &["rev-parse", "--verify", name])?)
        .trim()
        .to_owned())
}

/// Messages of a ref's reflog, newest first, read by C Git on either backend.
fn reflog(root: &Path, name: &str) -> Result<Vec<String>> {
    let output = git_command(root)
        .args(["reflog", "show", "--format=%H %gs", name])
        .output()?;
    if !output.status.success() {
        return Ok(Vec::new());
    }
    Ok(text(&output).lines().map(str::to_owned).collect())
}

fn commit(root: &Path, message: &str) -> Result {
    git(root, &["commit", "-q", "--allow-empty", "-m", message])?;
    Ok(())
}

/// An upstream with branches, a lightweight and an annotated tag, plus two
/// clones made by C Git so both sides start from the same state.
struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new(hash: &str, backend: &str) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().to_path_buf();
        git(
            &root,
            &[
                "init",
                "-q",
                "-b",
                "main",
                "--object-format",
                hash,
                "--ref-format",
                backend,
                "up",
            ],
        )?;
        let up = root.join("up");
        commit(&up, "one")?;
        git(&up, &["branch", "feature"])?;
        git(&up, &["branch", "gone"])?;
        git(&up, &["tag", "light"])?;
        git(&up, &["tag", "-a", "-m", "annotated", "v1"])?;
        for side in ["git", "ours"] {
            git(&root, &["clone", "-q", "--ref-format", backend, "up", side])?;
        }
        Ok(Self { _temp: temp, root })
    }

    fn up(&self) -> PathBuf {
        self.root.join("up")
    }

    fn git(&self) -> PathBuf {
        self.root.join("git")
    }

    fn ours(&self) -> PathBuf {
        self.root.join("ours")
    }

    /// Fast-forward main, add a branch and tags, force-move feature and
    /// delete a branch, so fetch exercises every reflog classification.
    fn advance(&self) -> Result {
        let up = self.up();
        commit(&up, "two")?;
        git(&up, &["branch", "topic"])?;
        git(&up, &["tag", "-a", "-m", "followed", "v2"])?;
        git(&up, &["checkout", "-q", "--orphan", "rewrite"])?;
        commit(&up, "rewritten feature")?;
        git(&up, &["branch", "-f", "feature", "HEAD"])?;
        git(&up, &["checkout", "-q", "main"])?;
        git(&up, &["branch", "-q", "-D", "rewrite", "gone"])?;
        Ok(())
    }
}

#[test]
fn fetch_head_and_fetch_reflogs_match_c_git_across_formats() -> Result {
    for (hash, backend) in FORMATS {
        let fixture = Fixture::new(hash, backend)?;
        fixture.advance()?;
        git(&fixture.git(), &["fetch", "origin"])?;
        ok(&fixture.ours(), &["fetch", "origin"])?;
        let expected = fs::read(fixture.git().join(".git/FETCH_HEAD"))?;
        let actual = fs::read(fixture.ours().join(".git/FETCH_HEAD"))?;
        assert_eq!(
            String::from_utf8_lossy(&actual),
            String::from_utf8_lossy(&expected),
            "{hash} {backend}"
        );
        assert!(!actual.contains(&b'\r'), "FETCH_HEAD uses LF records");
        for name in [
            "refs/remotes/origin/main",
            "refs/remotes/origin/topic",
            "refs/remotes/origin/feature",
        ] {
            assert_eq!(
                reflog(&fixture.ours(), name)?,
                reflog(&fixture.git(), name)?,
                "{hash} {backend} {name}"
            );
        }
        let messages = reflog(&fixture.ours(), "refs/remotes/origin/feature")?;
        assert!(
            messages[0].ends_with("fetch origin: forced-update"),
            "{messages:?}"
        );
        assert!(
            reflog(&fixture.ours(), "refs/remotes/origin/main")?[0]
                .ends_with("fetch origin: fast-forward")
        );
        assert!(
            reflog(&fixture.ours(), "refs/remotes/origin/topic")?[0]
                .ends_with("fetch origin: storing head")
        );
        // Both implementations resolve the record written by the other.
        let main = rev(&fixture.up(), "main")?;
        for side in [fixture.git(), fixture.ours()] {
            assert_eq!(rev(&side, "FETCH_HEAD")?, main);
            assert_eq!(text(&ok(&side, &["rev-parse", "FETCH_HEAD"])?).trim(), main);
        }
        ok(&fixture.ours(), &["merge", "--ff-only", "FETCH_HEAD"])?;
        assert_eq!(rev(&fixture.ours(), "HEAD")?, main);
        git(&fixture.ours(), &["fsck", "--strict", "--no-progress"])?;
    }
    Ok(())
}

#[test]
fn fetch_head_merge_marking_follows_branch_configuration_and_urls() -> Result {
    for (hash, backend) in [("sha1", "files"), ("sha256", "reftable")] {
        let fixture = Fixture::new(hash, backend)?;
        fixture.advance()?;
        // A branch without upstream: every record is not-for-merge.
        for side in [fixture.git(), fixture.ours()] {
            git(&side, &["checkout", "-q", "-b", "local"])?;
        }
        git(&fixture.git(), &["fetch", "-q", "origin"])?;
        ok(&fixture.ours(), &["fetch", "-q", "origin"])?;
        let read = |side: &Path| fs::read_to_string(side.join(".git/FETCH_HEAD"));
        assert_eq!(read(&fixture.ours())?, read(&fixture.git())?);
        assert!(!read(&fixture.ours())?.contains("\t\t"));
        // A bare path with a trailing slash and `.git` suffix records HEAD.
        fs::rename(fixture.up(), fixture.root.join("up.git"))?;
        git(&fixture.git(), &["fetch", "-q", "../up.git/"])?;
        ok(&fixture.ours(), &["fetch", "-q", "../up.git/"])?;
        assert_eq!(read(&fixture.ours())?, read(&fixture.git())?);
        assert!(read(&fixture.ours())?.ends_with("\t\t../up\n"));
        // --no-write-fetch-head leaves the previous record in place.
        let before = read(&fixture.ours())?;
        ok(
            &fixture.ours(),
            &["fetch", "--no-write-fetch-head", "../up.git/"],
        )?;
        assert_eq!(read(&fixture.ours())?, before);
    }
    Ok(())
}

#[test]
fn pull_writes_fetch_head_and_pull_reflogs_like_c_git() -> Result {
    for (hash, backend) in FORMATS {
        let fixture = Fixture::new(hash, backend)?;
        fixture.advance()?;
        git(&fixture.git(), &["pull", "-q", "--ff-only"])?;
        ok(&fixture.ours(), &["pull", "--ff-only"])?;
        let read = |side: &Path| fs::read_to_string(side.join(".git/FETCH_HEAD"));
        assert_eq!(
            read(&fixture.ours())?,
            read(&fixture.git())?,
            "{hash} {backend}"
        );
        assert_eq!(rev(&fixture.ours(), "HEAD")?, rev(&fixture.up(), "main")?);
        let ours = reflog(&fixture.ours(), "refs/remotes/origin/main")?;
        assert!(
            ours[0].ends_with("pull --ff-only: fast-forward"),
            "{ours:?}"
        );
        // An explicit branch records only that branch, for merge.
        commit(&fixture.up(), "three")?;
        git(
            &fixture.git(),
            &["pull", "-q", "--ff-only", "origin", "main"],
        )?;
        ok(&fixture.ours(), &["pull", "--ff-only", "origin", "main"])?;
        assert_eq!(
            read(&fixture.ours())?,
            read(&fixture.git())?,
            "{hash} {backend}"
        );
        assert_eq!(read(&fixture.ours())?.lines().count(), 1);
    }
    Ok(())
}

#[test]
fn fetch_reflogs_follow_log_all_ref_updates() -> Result {
    for (hash, backend) in [("sha1", "files"), ("sha256", "reftable")] {
        let fixture = Fixture::new(hash, backend)?;
        fixture.advance()?;
        git(&fixture.up(), &["tag", "later"])?;
        for side in [fixture.git(), fixture.ours()] {
            git(&side, &["config", "core.logAllRefUpdates", "always"])?;
        }
        git(&fixture.git(), &["fetch", "origin"])?;
        ok(&fixture.ours(), &["fetch", "origin"])?;
        assert_eq!(
            reflog(&fixture.ours(), "refs/tags/later")?,
            reflog(&fixture.git(), "refs/tags/later")?
        );
        assert!(
            reflog(&fixture.ours(), "refs/tags/later")?[0].ends_with("fetch origin: storing tag")
        );
        let raw = |side: &Path| {
            fs::read_to_string(side.join(".git/logs/refs/tags/v2")).unwrap_or_default()
        };
        if backend == "files" {
            assert_eq!(
                raw(&fixture.ours()).split('\t').nth(1),
                raw(&fixture.git()).split('\t').nth(1)
            );
        }

        let fixture = Fixture::new(hash, backend)?;
        fixture.advance()?;
        for side in [fixture.git(), fixture.ours()] {
            git(&side, &["config", "core.logAllRefUpdates", "false"])?;
        }
        git(&fixture.git(), &["fetch", "origin"])?;
        ok(&fixture.ours(), &["fetch", "origin"])?;
        for name in ["refs/remotes/origin/topic", "refs/remotes/origin/main"] {
            assert_eq!(
                reflog(&fixture.ours(), name)?,
                reflog(&fixture.git(), name)?,
                "{hash} {backend} {name}"
            );
        }
        assert!(reflog(&fixture.ours(), "refs/remotes/origin/topic")?.is_empty());
    }
    Ok(())
}

fn compare(fixture: &Fixture, args: &[&str]) -> Result {
    let expected = git_command(&fixture.git()).args(args).output()?;
    let actual = rgit(&fixture.ours(), args)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?}: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(text(&actual), text(&expected), "{args:?}");
    Ok(())
}

#[test]
fn ls_remote_extended_flags_match_c_git() -> Result {
    for (hash, backend) in FORMATS {
        let fixture = Fixture::new(hash, backend)?;
        fixture.advance()?;
        git(&fixture.up(), &["tag", "v10"])?;
        git(&fixture.up(), &["tag", "v9"])?;
        let cases: &[&[&str]] = &[
            &["ls-remote"],
            &["ls-remote", "--symref"],
            &["ls-remote", "--heads", "--tags", "origin"],
            &["ls-remote", "--branches", "origin"],
            &["ls-remote", "-b", "-t", "origin"],
            &["ls-remote", "--refs", "origin"],
            &["ls-remote", "--refs", "--symref", "origin"],
            &["ls-remote", "--get-url"],
            &["ls-remote", "--get-url", "unconfigured"],
            &["ls-remote", "--exit-code", "origin", "refs/nonexistent"],
            &["ls-remote", "--exit-code", "origin", "main"],
            &["ls-remote", "origin", "main", "v1"],
            &["ls-remote", "origin", "HEAD"],
            &["ls-remote", "origin", "heads/m*"],
            &["ls-remote", "origin", "*ain"],
            &["ls-remote", "origin", "v1^{}"],
            &["ls-remote", "--symref", "origin", "HEAD"],
            &["ls-remote", "--heads", "origin", "HEAD"],
            &["ls-remote", "--sort=-refname", "origin"],
            &["ls-remote", "--sort=version:refname", "--tags", "origin"],
            &[
                "ls-remote",
                "--sort=v:refname",
                "--sort=-objectname",
                "origin",
            ],
            &["ls-remote", "--sort=objectname", "origin"],
            &["ls-remote", "-q", "origin"],
            &["ls-remote", "--tags", "origin", "v*"],
        ];
        for args in cases {
            compare(&fixture, args)?;
        }
        let refused = rgit(&fixture.ours(), &["ls-remote", "--sort=bogus", "origin"])?;
        assert_eq!(refused.status.code(), Some(128));
        let missing = rgit(
            &fixture.ours(),
            &["ls-remote", "--exit-code", "origin", "zz"],
        )?;
        assert_eq!(missing.status.code(), Some(2));
        assert!(missing.stdout.is_empty());
    }
    Ok(())
}

#[test]
fn ls_remote_get_url_applies_one_instead_of_rewrite() -> Result {
    let fixture = Fixture::new("sha1", "files")?;
    for side in [fixture.git(), fixture.ours()] {
        git(
            &side,
            &["config", "url.https://example.invalid/.insteadOf", "ex:"],
        )?;
        git(&side, &["remote", "add", "rewritten", "ex:repo.git"])?;
    }
    compare(&fixture, &["ls-remote", "--get-url", "rewritten"])?;
    compare(&fixture, &["ls-remote", "--get-url", "ex:other"])?;
    Ok(())
}

#[test]
fn remote_show_set_head_and_set_branches_match_c_git() -> Result {
    for (hash, backend) in FORMATS {
        let fixture = Fixture::new(hash, backend)?;
        fixture.advance()?;
        git(&fixture.up(), &["branch", "newb"])?;
        for side in [fixture.git(), fixture.ours()] {
            git(&side, &["branch", "-q", "--track", "feat", "origin/main"])?;
            git(&side, &["config", "branch.feat.rebase", "true"])?;
        }
        for args in [
            &["remote"][..],
            &["remote", "show"],
            &["remote", "show", "origin"],
            &["remote", "show", "-n", "origin"],
        ] {
            compare(&fixture, args)?;
        }
        for args in [
            &["remote", "set-head", "origin", "-d"][..],
            &["remote", "set-head", "origin", "-a"],
            &["remote", "set-head", "origin", "-a"],
            &["remote", "set-head", "origin", "feature"],
            &["remote", "set-head", "origin", "nosuch"],
            &["remote", "set-head", "origin", "--auto"],
            &["remote", "set-head", "nosuch", "--auto"],
            &["remote", "set-head", "origin", "--delete"],
            &["remote", "set-head", "origin", "-d"],
            &["remote", "set-head", "origin", "main"],
        ] {
            compare(&fixture, args)?;
            let head = |side: &Path| -> Result<String> {
                Ok(text(
                    &git_command(side)
                        .args(["symbolic-ref", "-q", "refs/remotes/origin/HEAD"])
                        .output()?,
                ))
            };
            assert_eq!(head(&fixture.ours())?, head(&fixture.git())?, "{args:?}");
        }
        let logged = reflog(&fixture.ours(), "refs/remotes/origin/HEAD")?;
        assert!(
            logged.iter().all(|line| line.ends_with("remote set-head")),
            "{logged:?}"
        );
        for args in [
            &["remote", "set-branches", "origin", "main", "feature"][..],
            &["remote", "set-branches", "--add", "origin", "x/*"],
            &["remote", "set-branches", "nosuch", "x"],
        ] {
            compare(&fixture, args)?;
            assert_eq!(
                fs::read_to_string(fixture.ours().join(".git/config"))?,
                fs::read_to_string(fixture.git().join(".git/config"))?,
                "{args:?}"
            );
        }
        compare(&fixture, &["remote", "show", "-n", "origin"])?;
        compare(&fixture, &["remote", "show", "origin"])?;
        for side in [fixture.git(), fixture.ours()] {
            git(
                &side,
                &[
                    "config",
                    "remote.origin.push",
                    "refs/heads/main:refs/heads/other",
                ],
            )?;
            git(
                &side,
                &[
                    "config",
                    "--add",
                    "remote.origin.push",
                    "+refs/heads/fe*:refs/heads/x*",
                ],
            )?;
        }
        compare(&fixture, &["remote", "show", "origin"])?;
        compare(&fixture, &["remote", "show", "-n", "origin"])?;
        git(&fixture.ours(), &["fsck", "--strict", "--no-progress"])?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// git:// daemon transport

/// A pure-Rust loopback Git daemon serving rgit's upload-pack and
/// upload-archive services. `legacy` ignores `version=2`, exercising the
/// v0 fallback. Requests are recorded for request-format assertions.
pub(super) struct Daemon {
    port: u16,
    stop: Arc<AtomicBool>,
    requests: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Daemon {
    pub(super) fn start(base: &Path, legacy: bool) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let base = base.to_path_buf();
        let (flag, log) = (stop.clone(), requests.clone());
        let thread = thread::spawn(move || {
            while !flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = serve(stream, &base, legacy, &log);
                    }
                    Err(_) => thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        Ok(Self {
            port,
            stop,
            requests,
            thread: Some(thread),
        })
    }

    pub(super) fn url(&self, path: &str) -> String {
        format!("git://127.0.0.1:{}/{path}", self.port)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn read_packet(stream: &mut impl Read) -> Result<Vec<u8>> {
    let mut length = [0; 4];
    stream.read_exact(&mut length)?;
    let length = usize::from_str_radix(std::str::from_utf8(&length)?, 16)?;
    let mut payload = vec![0; length.saturating_sub(4)];
    stream.read_exact(&mut payload)?;
    Ok(payload)
}

fn serve(
    stream: TcpStream,
    base: &Path,
    legacy: bool,
    log: &std::sync::Mutex<Vec<Vec<u8>>>,
) -> Result {
    use rgit_core::transport::server::{self, Protocol, ServiceMode};
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(20)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let request = read_packet(&mut reader)?;
    log.lock().map_err(|_| "poisoned")?.push(request.clone());
    let mut fields = request.split(|&byte| byte == 0);
    let command = fields.next().ok_or("request")?;
    let extra: Vec<&[u8]> = fields.skip(1).filter(|field| !field.is_empty()).collect();
    let space = command.iter().position(|&b| b == b' ').ok_or("service")?;
    let (service, path) = (&command[..space], &command[space + 1..]);
    let repo = server::open(&base.join(std::str::from_utf8(&path[1..])?))?;
    let mut output = stream.try_clone()?;
    let version = if legacy {
        Protocol::V0
    } else {
        Protocol::negotiate(&extra.join(&b':'))
    };
    match service {
        b"git-upload-pack" => server::upload_pack(
            &repo,
            version,
            ServiceMode::Stateful,
            &mut reader,
            &mut output,
        )?,
        b"git-upload-archive" => server::upload_archive(&repo, &mut reader, &mut output)?,
        _ => return Err("unsupported service".into()),
    }
    output.flush()?;
    let _ = stream.shutdown(Shutdown::Both);
    Ok(())
}

#[test]
fn git_daemon_transport_lists_clones_fetches_and_archives_v2_and_v0() -> Result {
    for (hash, backend) in FORMATS {
        for legacy in [false, true] {
            let fixture = Fixture::new(hash, backend)?;
            let daemon = Daemon::start(&fixture.root, legacy)?;
            let url = daemon.url("up");
            let expected = text(&git(&fixture.root, &["ls-remote", "./up"])?);
            let listed = ok(&fixture.root, &["ls-remote", &url])?;
            assert_eq!(text(&listed), expected, "{hash} {backend} legacy={legacy}");
            let symref = ok(&fixture.root, &["ls-remote", "--symref", &url, "HEAD"])?;
            assert!(text(&symref).starts_with("ref: refs/heads/main\tHEAD\n"));

            ok(
                &fixture.root,
                &["clone", "--ref-format", backend, &url, "cloned"],
            )?;
            let cloned = fixture.root.join("cloned");
            assert_eq!(rev(&cloned, "HEAD")?, rev(&fixture.up(), "main")?);
            git(&cloned, &["fsck", "--strict", "--no-progress"])?;

            fixture.advance()?;
            ok(&cloned, &["fetch", "origin"])?;
            assert_eq!(
                rev(&cloned, "refs/remotes/origin/feature")?,
                rev(&fixture.up(), "feature")?
            );
            let fetch_head = fs::read_to_string(cloned.join(".git/FETCH_HEAD"))?;
            let main = rev(&fixture.up(), "main")?;
            assert!(
                fetch_head.starts_with(&format!("{main}\t\tbranch 'main' of {url}\n")),
                "{fetch_head}"
            );
            git(&cloned, &["fsck", "--strict", "--no-progress"])?;

            let archive = ok(
                &fixture.root,
                &[
                    "archive",
                    "--format=tar",
                    &format!("--remote={url}"),
                    "main",
                ],
            )?;
            // The served archive is byte-identical to a local rgit archive.
            let local = ok(&fixture.up(), &["archive", "--format=tar", "main"])?;
            assert_eq!(archive.stdout, local.stdout);
            assert!(!archive.stdout.is_empty());

            let requests = daemon.requests.lock().map_err(|_| "poisoned")?;
            let host = format!("host=127.0.0.1:{}", daemon.port);
            assert!(requests.iter().any(|request| {
                request.starts_with(b"git-upload-pack /up\0")
                    && request.windows(host.len()).any(|w| w == host.as_bytes())
                    && request.ends_with(b"\0\0version=2\0")
            }));
            assert!(
                requests
                    .iter()
                    .any(|request| request.starts_with(b"git-upload-archive /up\0"))
            );
        }
    }
    Ok(())
}

#[test]
fn git_daemon_transport_is_read_only_and_policy_gated() -> Result {
    let fixture = Fixture::new("sha1", "files")?;
    let daemon = Daemon::start(&fixture.root, false)?;
    let url = daemon.url("up");
    let ours = fixture.ours();
    git(&ours, &["remote", "add", "daemon", &url])?;
    let push = rgit(&ours, &["push", "daemon", "main"])?;
    assert!(!push.status.success());
    assert!(String::from_utf8_lossy(&push.stderr).contains("read-only"));

    for config in ["protocol.git.allow=never", "protocol.allow=never"] {
        let refused = rgit(&ours, &["-c", config, "ls-remote", &url])?;
        assert!(!refused.status.success(), "{config}");
    }
    let allowed = rgit(
        &ours,
        &[
            "-c",
            "protocol.allow=never",
            "-c",
            "protocol.git.allow=always",
            "ls-remote",
            &url,
        ],
    )?;
    assert!(allowed.status.success());
    let user = rgit_command(&ours)
        .env("GIT_PROTOCOL_FROM_USER", "0")
        .args(["-c", "protocol.git.allow=user", "ls-remote", &url])
        .output()?;
    assert!(!user.status.success());
    let listed = rgit_command(&ours)
        .env("GIT_ALLOW_PROTOCOL", "https:ssh")
        .args(["ls-remote", &url])
        .output()?;
    assert!(!listed.status.success());
    let listed = rgit_command(&ours)
        .env("GIT_ALLOW_PROTOCOL", "git")
        .args(["ls-remote", &url])
        .output()?;
    assert!(listed.status.success());
    let invalid = rgit(
        &ours,
        &["-c", "protocol.git.allow=sometimes", "ls-remote", &url],
    )?;
    assert!(!invalid.status.success());
    // Repository-local policy is honored as well.
    git(&ours, &["config", "protocol.git.allow", "never"])?;
    assert!(!rgit(&ours, &["fetch", "daemon"])?.status.success());
    Ok(())
}

/// A daemon that answers with hostile bytes: every response must fail
/// promptly rather than hang or allocate without bound.
#[test]
fn git_daemon_transport_rejects_hostile_responses_with_bounded_io() -> Result {
    let responses: Vec<Vec<u8>> = vec![
        b"0011ERR denied\n".to_vec(),
        b"zzzz".to_vec(),
        b"0003".to_vec(),
        b"ffff".to_vec(),
        b"000eversion 2\n".to_vec(),
        b"0032".to_vec(),
        Vec::new(),
        // v0 advertisement without capabilities.
        b"003f0000000000000000000000000000000000000000 refs/heads/main\n0000".to_vec(),
    ];
    for response in responses {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let reply = response.clone();
        let server = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = read_packet(&mut stream);
                let _ = stream.write_all(&reply);
                let _ = stream.shutdown(Shutdown::Write);
            }
        });
        let root = tempfile::tempdir()?;
        let started = std::time::Instant::now();
        let output = rgit(
            root.path(),
            &["ls-remote", &format!("git://127.0.0.1:{port}/x")],
        )?;
        assert!(
            !output.status.success(),
            "{:?}",
            String::from_utf8_lossy(&response)
        );
        assert!(started.elapsed() < Duration::from_secs(30));
        let _ = server.join();
    }
    for url in [
        "git://127.0.0.1:0/x",
        "git://user@127.0.0.1/x",
        "git://127.0.0.1/",
        "git://127.0.0.1/x?y",
    ] {
        let root = tempfile::tempdir()?;
        assert!(
            !rgit(root.path(), &["ls-remote", url])?.status.success(),
            "{url}"
        );
    }
    Ok(())
}

/// Interoperate with C Git's own daemon when it is installed and can bind.
#[test]
fn c_git_daemon_interoperates_with_rgit_git_transport() -> Result {
    let fixture = Fixture::new("sha1", "files")?;
    let port = {
        let probe = TcpListener::bind("127.0.0.1:0")?;
        probe.local_addr()?.port()
    };
    let mut child = match git_command(&fixture.root)
        .args([
            "daemon",
            "--export-all",
            "--reuseaddr",
            "--listen=127.0.0.1",
            &format!("--port={port}"),
            "--enable=upload-archive",
            &format!("--base-path={}", fixture.root.display()),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            eprintln!("skipping C Git daemon oracle: {error}");
            return Ok(());
        }
    };
    let result = (|| -> Result {
        let url = format!("git://127.0.0.1:{port}/up");
        let mut ready = false;
        for _ in 0..200 {
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                ready = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        if !ready {
            eprintln!("skipping C Git daemon oracle: daemon did not listen");
            return Ok(());
        }
        let expected = git(&fixture.root, &["ls-remote", &url])?;
        assert_eq!(
            text(&ok(&fixture.root, &["ls-remote", &url])?),
            text(&expected)
        );
        ok(&fixture.root, &["clone", &url, "from-daemon"])?;
        let cloned = fixture.root.join("from-daemon");
        assert_eq!(rev(&cloned, "HEAD")?, rev(&fixture.up(), "main")?);
        fixture.advance()?;
        ok(&cloned, &["fetch", "origin"])?;
        // Check rgit's packs directly, then keep Git's follow-up fetch from
        // starting detached maintenance during the second pack scan.
        git(&cloned, &["fsck", "--strict", "--no-progress"])?;
        git(&cloned, &["fetch", "--no-auto-maintenance", "-q", "origin"])?;
        git(&cloned, &["fsck", "--strict", "--no-progress"])?;
        let ours = ok(
            &fixture.root,
            &[
                "archive",
                "--format=tar",
                &format!("--remote={url}"),
                "main",
            ],
        )?;
        let theirs = git(
            &fixture.root,
            &[
                "archive",
                "--format=tar",
                &format!("--remote={url}"),
                "main",
            ],
        )?;
        assert_eq!(ours.stdout, theirs.stdout);
        Ok(())
    })();
    let _ = child.kill();
    let _ = child.wait();
    result
}

// ---------------------------------------------------------------------------
// Crash recovery (ADR-0003 failpoints)

fn crash(root: &Path, point: &str, args: &[&str]) -> Result<Output> {
    let output = rgit_command(root)
        .env("RGIT_FAILPOINT", point)
        .args(args)
        .output()?;
    assert!(!output.status.success(), "{point} did not stop {args:?}");
    Ok(output)
}

fn locks(root: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut pending = vec![root.join(".git")];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "lock") {
                found.push(path);
            }
        }
    }
    found.sort();
    Ok(found)
}

#[test]
fn fetch_head_and_fetch_reflog_failpoints_recover_after_lock_removal() -> Result {
    for (hash, backend) in FORMATS {
        // Interrupted before FETCH_HEAD publication: refs are new, the old
        // FETCH_HEAD (here absent) remains and only our lock is left.
        let fixture = Fixture::new(hash, backend)?;
        fixture.advance()?;
        let ours = fixture.ours();
        crash(
            &ours,
            "transport.fetch-head-before-rename",
            &["fetch", "origin"],
        )?;
        assert!(!ours.join(".git/FETCH_HEAD").exists());
        assert_eq!(
            rev(&ours, "refs/remotes/origin/main")?,
            rev(&fixture.up(), "main")?
        );
        assert_eq!(locks(&ours)?, vec![ours.join(".git/FETCH_HEAD.lock")]);
        assert!(!rgit(&ours, &["fetch", "origin"])?.status.success());
        fs::remove_file(ours.join(".git/FETCH_HEAD.lock"))?;
        ok(&ours, &["fetch", "origin"])?;
        assert_eq!(rev(&ours, "FETCH_HEAD")?, rev(&fixture.up(), "main")?);
        git(&ours, &["fsck", "--strict", "--no-progress"])?;

        // Interrupted with all ref locks held: nothing is visible.
        let fixture = Fixture::new(hash, backend)?;
        fixture.advance()?;
        let ours = fixture.ours();
        let before = rev(&ours, "refs/remotes/origin/main")?;
        crash(&ours, "transport.refs-locked", &["fetch", "origin"])?;
        assert_eq!(rev(&ours, "refs/remotes/origin/main")?, before);
        assert!(reflog(&ours, "refs/remotes/origin/topic")?.is_empty());
        for lock in locks(&ours)? {
            fs::remove_file(lock)?;
        }
        if backend == "reftable" {
            // Unlisted tables from the interrupted writer are harmless.
            ok(&ours, &["fetch", "origin"])?;
        } else {
            ok(&ours, &["fetch", "origin"])?;
        }
        assert_eq!(
            rev(&ours, "refs/remotes/origin/main")?,
            rev(&fixture.up(), "main")?
        );
        git(&ours, &["fsck", "--strict", "--no-progress"])?;

        if backend == "files" {
            // Interrupted after the first reflog line, before its rename: the
            // reflog records an update whose object is already available.
            let fixture = Fixture::new(hash, backend)?;
            fixture.advance()?;
            let ours = fixture.ours();
            let old = rev(&ours, "refs/remotes/origin/feature")?;
            crash(&ours, "transport.ref-logged", &["fetch", "origin"])?;
            assert_eq!(rev(&ours, "refs/remotes/origin/feature")?, old);
            let logged = fs::read_to_string(ours.join(".git/logs/refs/remotes/origin/feature"))?;
            assert!(
                logged.trim_end().ends_with("fetch origin: forced-update"),
                "{logged}"
            );
            git(&ours, &["fsck", "--strict", "--no-progress"])?;
            for lock in locks(&ours)? {
                fs::remove_file(lock)?;
            }
            ok(&ours, &["fetch", "origin"])?;
            assert_eq!(
                rev(&ours, "refs/remotes/origin/feature")?,
                rev(&fixture.up(), "feature")?
            );
        }
    }
    Ok(())
}

#[test]
fn set_head_and_set_branches_failpoints_leave_whole_old_state() -> Result {
    for (hash, backend) in FORMATS {
        let fixture = Fixture::new(hash, backend)?;
        let ours = fixture.ours();
        let point = if backend == "reftable" {
            "symbolic-ref.prepared"
        } else {
            "lock.before-rename"
        };
        crash(&ours, point, &["remote", "set-head", "origin", "feature"])?;
        assert_eq!(
            text(&git(&ours, &["symbolic-ref", "refs/remotes/origin/HEAD"])?).trim(),
            "refs/remotes/origin/main"
        );
        for lock in locks(&ours)? {
            fs::remove_file(lock)?;
        }
        ok(&ours, &["remote", "set-head", "origin", "feature"])?;
        assert_eq!(
            text(&git(&ours, &["symbolic-ref", "refs/remotes/origin/HEAD"])?).trim(),
            "refs/remotes/origin/feature"
        );

        let config = fs::read(ours.join(".git/config"))?;
        crash(
            &ours,
            "config.before-publish",
            &["remote", "set-branches", "origin", "main"],
        )?;
        assert_eq!(fs::read(ours.join(".git/config"))?, config);
        assert_eq!(locks(&ours)?, vec![ours.join(".git/config.lock")]);
        fs::remove_file(ours.join(".git/config.lock"))?;
        ok(&ours, &["remote", "set-branches", "origin", "main"])?;
        assert_eq!(
            text(&git(
                &ours,
                &["config", "--get-all", "remote.origin.fetch"]
            )?),
            "+refs/heads/main:refs/remotes/origin/main\n"
        );
        let _ = hash;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Native APFS shared-mapping gates

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_live_and_final_unmap_fetch_head_and_set_head() -> Result {
    use std::time::{SystemTime, UNIX_EPOCH};

    fn mapped(root: &Path, phase: &str, argv: &[&[&str]]) -> Result<Option<Vec<i32>>> {
        let helper = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/lifecycle_support/apfs_write_gate.py");
        let mut child = Command::new("python3");
        child
            .arg("-I")
            .arg(helper)
            .arg(root)
            .arg(phase)
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"));
        for args in argv {
            child
                .args(["::command::", env!("CARGO_BIN_EXE_rgit"), "-C"])
                .arg(root)
                .args(*args);
        }
        let output = child.output()?;
        let log = String::from_utf8(output.stdout)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if log.contains("STATUS SKIP") {
            eprintln!("{log}");
            return Ok(None);
        }
        assert!(log.contains("STATUS PASS"), "{log}");
        eprintln!("{log}");
        log.lines()
            .filter_map(|line| line.strip_prefix("RESULT "))
            .map(|line| {
                line.split_ascii_whitespace()
                    .next()
                    .ok_or_else(|| "missing status".into())
                    .and_then(|code| code.parse::<i32>().map_err(Into::into))
            })
            .collect::<Result<Vec<_>>>()
            .map(Some)
    }

    for phase in ["live", "final-unmap"] {
        for (hash, backend) in FORMATS {
            let fixture = Fixture::new(hash, backend)?;
            let ours = fixture.ours();
            fs::write(ours.join("mapped"), vec![b'A'; 8192])?;
            fs::File::options()
                .write(true)
                .open(ours.join("mapped"))?
                .set_modified(UNIX_EPOCH + Duration::from_secs(1_600_000_000))?;
            git(&ours, &["add", "mapped"])?;
            commit(&ours, "mapped")?;
            fixture.advance()?;
            let Some(results) = mapped(
                &ours,
                phase,
                &[
                    &["fetch", "origin"],
                    &["remote", "set-head", "origin", "-a"],
                    &["remote", "set-branches", "--add", "origin", "extra"],
                    &["rev-parse", "FETCH_HEAD"],
                ],
            )?
            else {
                continue;
            };
            assert_eq!(results, vec![0, 0, 0, 0], "{phase} {hash} {backend}");
            // The mapped worktree change is never staged by these commands.
            assert_eq!(fs::read(ours.join("mapped"))?, vec![b'@'; 8192]);
            assert_eq!(
                git(&ours, &["show", "HEAD:mapped"])?.stdout,
                vec![b'A'; 8192]
            );
            assert_eq!(rev(&ours, "FETCH_HEAD")?, rev(&fixture.up(), "main")?);
            assert!(
                reflog(&ours, "refs/remotes/origin/feature")?[0]
                    .ends_with("fetch origin: forced-update")
            );
            assert!(
                text(&git(
                    &ours,
                    &["config", "--get-all", "remote.origin.fetch"]
                )?)
                .contains("refs/heads/extra")
            );
            git(&ours, &["fsck", "--strict", "--no-progress"])?;
            let _ = SystemTime::now();
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Test isolation and credential-cache reliability

#[test]
fn cargo_test_environment_isolates_global_and_system_git_config() {
    // `.cargo/config.toml` supplies these unless the caller overrides them.
    assert!(std::env::var_os("GIT_CONFIG_GLOBAL").is_some());
    assert!(std::env::var_os("GIT_CONFIG_NOSYSTEM").is_some());
}

#[cfg(unix)]
#[test]
fn credential_cache_daemon_serves_concurrent_clients() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path().to_path_buf();
    let socket = root.join("cache/socket");
    let option = format!("--socket={}", socket.display());
    let send = |args: &[&str], input: &[u8]| -> Result<Output> {
        let mut child = rgit_command(&root)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        child.stdin.take().ok_or("stdin")?.write_all(input)?;
        Ok(child.wait_with_output()?)
    };
    let stored = send(
        &["credential-cache", &option, "store"],
        b"protocol=https\nhost=example.test\nusername=u\npassword=p\n\n",
    )?;
    assert!(stored.status.success(), "{stored:?}");
    let failures = Arc::new(std::sync::Mutex::new(Vec::new()));
    let workers: Vec<_> = (0..12)
        .map(|_| {
            let root = root.clone();
            let option = option.clone();
            let failures = failures.clone();
            thread::spawn(move || {
                for _ in 0..4 {
                    let result = (|| -> Result<Output> {
                        let mut child = rgit_command(&root)
                            .args(["credential-cache", &option, "get"])
                            .stdin(std::process::Stdio::piped())
                            .stdout(std::process::Stdio::piped())
                            .stderr(std::process::Stdio::piped())
                            .spawn()?;
                        child
                            .stdin
                            .take()
                            .ok_or("stdin")?
                            .write_all(b"protocol=https\nhost=example.test\n\n")?;
                        Ok(child.wait_with_output()?)
                    })();
                    match result {
                        Ok(output)
                            if output.status.success()
                                && output.stdout == b"username=u\npassword=p\n" => {}
                        Ok(output) => failures
                            .lock()
                            .map(|mut failures| failures.push(format!("{output:?}")))
                            .unwrap_or_default(),
                        Err(error) => failures
                            .lock()
                            .map(|mut failures| failures.push(error.to_string()))
                            .unwrap_or_default(),
                    }
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().map_err(|_| "worker panicked")?;
    }
    let exit = send(&["credential-cache", &option, "exit"], b"")?;
    assert!(exit.status.success());
    let failures = failures.lock().map_err(|_| "poisoned")?;
    assert!(failures.is_empty(), "{failures:?}");
    Ok(())
}

#[test]
fn fork_sync_progress_stdout_and_lease_match_git() -> Result {
    for (hash, backend) in FORMATS {
        let fixture = Fixture::new(hash, backend)?;
        let old = rev(&fixture.up(), "HEAD")?;
        for name in ["git-origin", "ours-origin"] {
            git(
                &fixture.root,
                &["clone", "-q", "--bare", "--ref-format", backend, "up", name],
            )?;
        }
        let up = fixture.up();
        let dir = up.join("added/deep/files");
        std::fs::create_dir_all(&dir)?;
        for n in 0..72 {
            std::fs::write(dir.join(format!("{n}.txt")), format!("file {n}\n"))?;
        }
        git(&up, &["add", "."])?;
        commit(&up, "incoming")?;
        let new = rev(&up, "HEAD")?;
        let left = fixture.git();
        let right = fixture.ours();
        for (root, origin) in [(&left, "../git-origin"), (&right, "../ours-origin")] {
            git(root, &["remote", "set-url", "origin", origin])?;
            git(root, &["remote", "add", "upstream", "../up"])?;
            git(root, &["fetch", "-q", "upstream"])?;
            git(root, &["remote", "set-head", "upstream", "main"])?;
        }
        let lease = format!("--force-with-lease=refs/heads/main:{old}");
        let update = format!("{new}:refs/heads/main");
        for args in [
            &[
                "fetch",
                "--prune",
                "--progress",
                "--multiple",
                "origin",
                "upstream",
            ][..],
            &[
                "diff",
                "--name-only",
                "-z",
                "--diff-filter=A",
                "--no-renames",
                &old,
                &new,
                "--",
            ],
            &["status", "--porcelain"],
            &["merge", "--ff-only", "--progress", &new],
            &["push", "--progress", &lease, "--", "origin", &update],
            &["for-each-ref"],
            &["ls-files", "--stage", "-z"],
            &["status", "--porcelain"],
        ] {
            let expected = git(&left, args)?;
            let actual = ok(&right, args)?;
            assert_eq!(actual.stdout, expected.stdout, "{args:?} {hash}/{backend}");
        }
        for root in [&right, &fixture.root.join("ours-origin")] {
            assert_eq!(rev(root, "HEAD")?, new);
            git(root, &["fsck", "--strict"])?;
        }
        assert!(
            !rgit(
                &right,
                &[
                    "push",
                    "--progress",
                    &lease,
                    "--",
                    "origin",
                    &format!("{old}:refs/heads/main")
                ]
            )?
            .status
            .success()
        );
        assert_eq!(rev(&fixture.root.join("ours-origin"), "HEAD")?, new);
    }
    Ok(())
}

#[test]
fn fast_forward_counts_repeated_lines_and_preserves_text_rules() -> Result {
    let fixture = Fixture::new("sha1", "files")?;
    let up = fixture.up();
    let make = |side: &str| -> Result {
        let border = "}\n".repeat(16);
        let run = format!("{side}\n").repeat(8);
        fs::write(up.join("shared"), format!("{border}{run}}}\n{run}{border}"))?;
        let mut lines = String::new();
        for i in 0..1500 {
            if i % 7 == 0 {
                lines.push_str(side);
            }
            lines.push_str(&format!("record {i}\n"));
        }
        fs::write(up.join("many"), lines)?;
        git(&up, &["add", "."])?;
        commit(&up, side)
    };
    fs::write(
        up.join(".gitattributes"),
        "* text=auto eol=lf\n*.cmd text eol=crlf\n",
    )?;
    // Cross the bulk threshold with many paths but very few distinct
    // objects. Retain one CRLF worktree preimage of an indexed LF blob.
    let dir = up.join("nested/paths");
    fs::create_dir_all(&dir)?;
    for n in 0..1024 {
        fs::write(dir.join(format!("{n}.txt")), b"old\n")?;
    }
    make("old")?;
    let old = rev(&up, "HEAD")?;
    for n in 0..1024 {
        fs::write(dir.join(format!("{n}.txt")), b"new\n")?;
    }
    fs::write(up.join("script.cmd"), b"first\nsecond\n")?;
    make("new")?;
    let new = rev(&up, "HEAD")?;
    let left = fixture.git();
    let right = fixture.ours();
    for repo in [&left, &right] {
        git(repo, &["fetch", "-q", "origin"])?;
        git(repo, &["reset", "--hard", &old])?;
    }
    let converted = right.join("nested/paths/17.txt");
    fs::write(&converted, b"old\r\n")?;
    for args in [
        &["diff", "--numstat", &old, &new][..],
        &["merge", "--ff-only", "--progress", &new],
        &["status", "--porcelain"],
    ] {
        assert_eq!(ok(&right, args)?.stdout, git(&left, args)?.stdout);
    }
    assert_eq!(fs::read(converted)?, b"new\n");
    assert_eq!(fs::read(right.join("script.cmd"))?, b"first\r\nsecond\r\n");
    Ok(())
}
