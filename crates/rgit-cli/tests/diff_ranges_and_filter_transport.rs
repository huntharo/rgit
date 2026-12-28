//! Independent C Git fixtures for PWR-581.
#![forbid(unsafe_code)]

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::Path,
    process::{Child, Command, Output, Stdio},
};

use crate::{
    support::{Result, git, git_command, rgit},
    transport_http::Server,
    transport_local::file_url,
    transport_remote_fetch_head::Daemon,
};

const MATRIX: [(&str, &str); 4] = [
    ("sha1", "files"),
    ("sha1", "reftable"),
    ("sha256", "files"),
    ("sha256", "reftable"),
];

fn init(root: &Path, hash: &str, refs: &str) -> Result<bool> {
    let output = git_command(root)
        .args([
            "init",
            "-q",
            "-b",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            refs,
        ])
        .output()?;
    if output.status.success() {
        return Ok(true);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if refs == "reftable" && std::env::var_os("CI").is_none() && stderr.contains("unknown option") {
        eprintln!("SKIP {hash}/{refs}: C Git lacks reftable fixture support");
        return Ok(false);
    }
    Err(format!("git init {hash}/{refs}: {stderr}").into())
}

fn commit(root: &Path, message: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", message])?;
    Ok(())
}

fn check_output(output: Output, args: &[&str]) -> Result<Output> {
    if !output.status.success() {
        return Err(format!("{args:?}: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    Ok(output)
}

fn run(root: &Path, args: &[&str]) -> Result<Output> {
    check_output(rgit(root, args)?, args)
}

fn text(output: Output) -> Result<String> {
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn revision(root: &Path, name: &str) -> Result<String> {
    text(git(root, &["rev-parse", name])?)
}

fn diff(root: &Path, args: &[&str]) -> Result {
    let args = [&["diff"], args].concat();
    let expected = git_command(root).args(&args).output()?;
    let actual = rgit(root, &args)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?}\n{actual:?}\n{expected:?}"
    );
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    if expected.status.code() == Some(129) {
        assert!(actual.stderr.starts_with(b"usage: rgit diff"));
    } else {
        assert_eq!(
            String::from_utf8_lossy(&actual.stderr),
            String::from_utf8_lossy(&expected.stderr),
            "{args:?}"
        );
    }
    Ok(())
}

fn commit_tree(root: &Path, name: &str, treeish: &str, parents: &[&str], date: i64) -> Result {
    let date = format!("{date} +0000");
    let mut command = git_command(root);
    command
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .args(["commit-tree", &format!("{treeish}^{{tree}}"), "-m", name]);
    for parent in parents {
        command.args(["-p", parent]);
    }
    let id = text(check_output(command.output()?, &["commit-tree", name])?)?;
    git(root, &["update-ref", &format!("refs/heads/{name}"), &id])?;
    Ok(())
}

#[test]
fn diff_range_endpoints_output_and_errors_match_c_git() -> Result {
    for (hash, refs) in MATRIX {
        let temp = tempfile::tempdir()?;
        let repo = temp.path();
        if !init(repo, hash, refs)? {
            continue;
        }
        #[cfg(not(windows))]
        diff(repo, &["..."])?;
        #[cfg(windows)]
        {
            // Win32 lstat("...") strips trailing dots, so C Git treats this
            // as a worktree path. rgit refuses the unresolved range.
            let output = rgit(repo, &["diff", "..."])?;
            assert_eq!(output.status.code(), Some(128), "{output:?}");
            assert!(output.stdout.is_empty());
            assert!(
                output
                    .stderr
                    .starts_with(b"fatal: ambiguous argument '...'")
            );
        }
        for args in [&["..missing"][..], &["missing...", "--"], &["...", "--"]] {
            diff(repo, args)?;
        }
        git(repo, &["config", "core.whitespace", "blank-at-eol"])?;
        fs::write(repo.join("f"), "alpha blue\n")?;
        commit(repo, "root")?;
        git(repo, &["branch", "base"])?;
        fs::write(repo.join("f"), "alpha green\n")?;
        fs::write(repo.join("left.txt"), "left\n")?;
        commit(repo, "left")?;
        git(repo, &["branch", "left"])?;
        git(repo, &["checkout", "-q", "-b", "right", "base"])?;
        fs::write(repo.join("f"), "alpha red \n")?;
        fs::write(repo.join("right.txt"), "right\n")?;
        commit(repo, "right")?;

        for range in [
            "left..right",
            "left...right",
            "..left",
            "left..",
            "...left",
            "left...",
            "...",
        ] {
            for flags in [
                None,
                Some("--stat"),
                Some("--numstat"),
                Some("--name-only"),
                Some("--name-status"),
                Some("--word-diff=plain"),
                Some("--word-diff=porcelain"),
                Some("--check"),
            ] {
                let mut args: Vec<&str> = flags.into_iter().collect();
                args.extend([range, "--", "f"]);
                diff(repo, &args)?;
            }
        }
        // Without --, a bare parent is a path outside this worktree.
        crate::support::same(repo, &["diff", ".."])?;
        for args in [
            &["..", "--", "f"][..],
            &["--cached", "left..right"],
            &["--cached", "...left", "--", "f"],
            &["--cached", "..", "--", "f"],
            &["--cached", "...missing", "--"],
            &["left..missing"],
            &["missing...right", "--", "f"],
            &["left^{tree}..right^{tree}", "--", "f"],
            &["left^{tree}...right", "--", "f"],
        ] {
            diff(repo, args)?;
        }

        commit_tree(repo, "unrelated", "right", &[], 1_000_000_000)?;
        diff(repo, &["left..unrelated"])?;
        diff(repo, &["left...unrelated"])?;

        for (a_date, b_date) in [
            (1_000_000_001, 1_000_000_002),
            (1_000_000_001, 1_000_000_001),
        ] {
            commit_tree(repo, "aa", "left", &["base"], a_date)?;
            commit_tree(repo, "bb", "right", &["base"], b_date)?;
            commit_tree(repo, "cross-a", "right", &["aa", "bb"], 1_000_000_003)?;
            commit_tree(repo, "cross-b", "left", &["bb", "aa"], 1_000_000_003)?;
            diff(repo, &["cross-a...cross-b", "--", "f"])?;
            diff(repo, &["cross-b...cross-a", "--", "f"])?;
        }
        // A common commit can be visited from the left before the other
        // side reaches either base. The first visit alone cannot break ties.
        commit_tree(repo, "wrap-b", "right", &["bb"], 1_000_000_000)?;
        commit_tree(repo, "wrap-a", "left", &["aa"], 1_000_000_000)?;
        commit_tree(
            repo,
            "late-cross",
            "left",
            &["wrap-b", "wrap-a"],
            1_000_000_003,
        )?;
        diff(repo, &["cross-a...late-cross", "--", "f"])?;
        for version in ["1", "2"] {
            git(
                repo,
                &[
                    "-c",
                    &format!("commitGraph.generationVersion={version}"),
                    "commit-graph",
                    "write",
                    "--reachable",
                ],
            )?;
            diff(repo, &["cross-a...late-cross", "--", "f"])?;
        }
    }
    Ok(())
}

const SPARSE: &str = "sparse:oid=HEAD:sp+ec%";
const COMBINED: &str =
    "combine:blob:limit=16+combine:sparse:oid=HEAD:sp%252bec%2525%2bblob:limit=32";

fn filter_fixture(repo: &Path, hash: &str, refs: &str) -> Result<bool> {
    if !init(repo, hash, refs)? {
        return Ok(false);
    }
    git(repo, &["config", "uploadpack.allowfilter", "true"])?;
    git(repo, &["config", "uploadpack.allowanysha1inwant", "true"])?;
    fs::create_dir_all(repo.join("in"))?;
    fs::create_dir_all(repo.join("out"))?;
    fs::write(repo.join("in/shared"), "shared\n")?;
    fs::write(repo.join("out/shared"), "shared\n")?;
    fs::write(
        repo.join("in/large"),
        "long enough to be omitted by blob:limit=16\n",
    )?;
    fs::write(repo.join("out/later"), "later\n")?;
    fs::write(repo.join("out/never"), "omitted\n")?;
    fs::write(repo.join("sp+ec%"), "/in/\n")?;
    commit(repo, "initial")?;
    Ok(true)
}

fn objects(repo: &Path) -> Result<Vec<u8>> {
    Ok(git(
        repo,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ],
    )?
    .stdout)
}

fn assert_objects(repo: &Path, expected: &Path) -> Result {
    assert_eq!(
        objects(repo)?,
        objects(expected)?,
        "object set in {}",
        repo.display()
    );
    assert_eq!(revision(repo, "HEAD")?, revision(expected, "HEAD")?);
    git(repo, &["fsck", "--strict"])?;
    Ok(())
}

fn offline(repo: &Path, oid: &str) -> Result<bool> {
    Ok(Command::new(env!("CARGO_BIN_EXE_rgit"))
        .arg("-C")
        .arg(repo)
        .args(["cat-file", "-t", oid])
        .env("GIT_NO_LAZY_FETCH", "1")
        .output()?
        .status
        .success())
}

#[test]
fn filtered_local_clones_round_trip_between_implementations() -> Result {
    for (hash, refs) in MATRIX {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let source = root.join("source");
        fs::create_dir(&source)?;
        if !filter_fixture(&source, hash, refs)? {
            continue;
        }
        git(&source, &["repack", "-ad"])?;
        git(&source, &["prune-packed"])?;
        let omitted = revision(&source, "HEAD:out/never")?;
        let kept = revision(&source, "HEAD:in/shared")?;
        let large = revision(&source, "HEAD:in/large")?;
        let ref_format = format!("--ref-format={refs}");
        let executable = env!("CARGO_BIN_EXE_rgit").replace('\'', "'\\''");
        let upload = format!("--upload-pack='{executable}' upload-pack");
        let url = file_url(&source)?;
        for (label, spec) in [("sparse", SPARSE), ("combined", COMBINED)] {
            let filter = format!("--filter={spec}");
            let clones = [
                format!("git-{label}"),
                format!("ours-{label}"),
                format!("served-{label}"),
            ];
            git(
                root,
                &[
                    "clone",
                    "--no-checkout",
                    &ref_format,
                    &filter,
                    &url,
                    &clones[0],
                ],
            )?;
            run(
                root,
                &[
                    "clone",
                    "--no-checkout",
                    &ref_format,
                    &filter,
                    &url,
                    &clones[1],
                ],
            )?;
            git(
                root,
                &[
                    "-c",
                    "protocol.version=2",
                    "clone",
                    "--no-checkout",
                    &ref_format,
                    &filter,
                    &upload,
                    &url,
                    &clones[2],
                ],
            )?;
            let expected = root.join(&clones[0]);
            let ours = root.join(&clones[1]);
            let served = root.join(&clones[2]);
            assert_objects(&ours, &expected)?;
            assert_objects(&served, &expected)?;
            assert_eq!(
                text(git(&ours, &["config", "remote.origin.promisor"])?)?,
                "true"
            );
            assert_eq!(
                text(git(&ours, &["config", "remote.origin.partialclonefilter"])?)?,
                spec
            );
            assert!(offline(&ours, &kept)?);
            assert!(!offline(&ours, &omitted)?);
            assert_eq!(offline(&ours, &large)?, spec == SPARSE);
            assert_eq!(
                run(&ours, &["cat-file", "blob", &omitted])?.stdout,
                b"omitted\n"
            );
            assert!(offline(&ours, &omitted)?);
            assert_eq!(
                git(&served, &["cat-file", "blob", &omitted])?.stdout,
                b"omitted\n"
            );
        }

        let depth_filter = "--filter=combine:tree:2+blob:none";
        git(
            root,
            &["clone", "--no-checkout", depth_filter, &url, "git-depth"],
        )?;
        run(
            root,
            &[
                "clone",
                "--no-checkout",
                depth_filter,
                "./source",
                "ours-depth",
            ],
        )?;
        assert_objects(&root.join("ours-depth"), &root.join("git-depth"))?;

        let late = revision(&source, "HEAD:out/later")?;
        let ours = root.join("ours-combined");
        assert!(!offline(&ours, &late)?);
        fs::rename(source.join("out/later"), source.join("in/later"))?;
        fs::write(source.join("out/new"), "new excluded content\n")?;
        commit(&source, "change which path reaches the blob")?;
        run(&ours, &["fetch", "origin"])?;
        let changed = root.join("ours-sparse");
        run(
            &changed,
            &["fetch", &format!("--filter={COMBINED}"), "origin"],
        )?;
        assert_eq!(
            text(git(
                &changed,
                &["config", "remote.origin.partialclonefilter"]
            )?)?,
            COMBINED
        );
        let refused = rgit(
            &changed,
            &["fetch", "--filter=sparse:oid=HEAD:missing", "origin"],
        )?;
        assert!(!refused.status.success());
        assert_eq!(
            text(git(
                &changed,
                &["config", "remote.origin.partialclonefilter"]
            )?)?,
            COMBINED
        );
        assert_eq!(revision(&ours, "origin/main")?, revision(&source, "HEAD")?);
        assert!(offline(&ours, &late)?);
        assert!(!offline(&ours, &revision(&source, "HEAD:out/new")?)?);
    }
    Ok(())
}

struct GitDaemon(Child);

impl GitDaemon {
    fn start(root: &Path) -> Result<(Self, String)> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        drop(listener);
        let child = git_command(root)
            .args([
                "daemon",
                "--listen=127.0.0.1",
                &format!("--port={}", address.port()),
                "--export-all",
                "--verbose",
                &format!("--base-path={}", root.display()),
            ])
            .arg(root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut daemon = Self(child);
        let stderr = daemon.0.stderr.take().ok_or("git daemon stderr")?;
        let mut log = BufReader::new(stderr);
        let mut readiness = String::new();
        log.read_line(&mut readiness)?;
        if !readiness.contains("Ready to rumble") {
            return Err(format!("git daemon did not start: {readiness}").into());
        }
        // Close the verbose stream only after the subprocess, avoiding a
        // broken pipe in the independent daemon during a connection.
        daemon.0.stderr = Some(log.into_inner());
        Ok((daemon, format!("git://{address}/server.git")))
    }
}

impl Drop for GitDaemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn filter_protocol_v2_interoperates_over_git_and_http() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let source = root.join("source");
    fs::create_dir(&source)?;
    filter_fixture(&source, "sha1", "files")?;
    git(root, &["clone", "--bare", "./source", "server.git"])?;
    let bare = root.join("server.git");
    git(&bare, &["config", "uploadpack.allowfilter", "true"])?;
    git(&bare, &["config", "uploadpack.allowanysha1inwant", "true"])?;
    let daemon = Daemon::start(root, false)?;
    let native_git = daemon.url("server.git");
    let (_cgit_daemon, cgit_git) = GitDaemon::start(root)?;
    let cgit_http = Server::start(root, None, false)?;
    let native_http = Server::start(root, None, true)?;
    let filter = format!("--filter={COMBINED}");
    for (name, url) in [
        ("rgit-native-git", native_git.as_str()),
        ("rgit-cgit-git", cgit_git.as_str()),
        ("rgit-cgit-http", cgit_http.url.as_str()),
        ("rgit-native-http", native_http.url.as_str()),
    ] {
        run(root, &["clone", "--no-checkout", &filter, url, name])?;
    }
    git(
        root,
        &[
            "clone",
            "--no-checkout",
            &filter,
            &native_git,
            "git-native-git",
        ],
    )?;
    git(
        root,
        &[
            "clone",
            "--no-checkout",
            &filter,
            &cgit_http.url,
            "git-cgit-http",
        ],
    )?;
    git(
        root,
        &[
            "clone",
            "--no-checkout",
            &filter,
            &native_http.url,
            "git-native-http",
        ],
    )?;
    let expected = root.join("git-cgit-http");
    for clone in [
        "rgit-native-git",
        "rgit-cgit-git",
        "rgit-cgit-http",
        "rgit-native-http",
        "git-native-git",
        "git-native-http",
    ] {
        assert_objects(&root.join(clone), &expected)?;
    }
    let refused = rgit(
        root,
        &[
            "clone",
            "--no-checkout",
            "--filter=sparse:oid=HEAD:missing",
            &native_git,
            "refused-over-git",
        ],
    )?;
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("malformed partial clone filter"));
    assert!(!root.join("refused-over-git").exists());
    cgit_http.finish();
    native_http.finish();
    Ok(())
}

fn write_blob(repo: &Path, contents: &[u8]) -> Result<String> {
    let mut child = git_command(repo)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("hash-object stdin")?
        .write_all(contents)?;
    text(check_output(child.wait_with_output()?, &["hash-object"])?)
}

#[test]
fn invalid_filters_and_oversize_sparse_blobs_fail_before_publication() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let source = root.join("source");
    fs::create_dir(&source)?;
    filter_fixture(&source, "sha1", "files")?;
    let mut contents = b"/in/\n".to_vec();
    contents.resize(8 * 1024 * 1024, b'\n');
    let at_limit = write_blob(&source, &contents)?;
    contents.push(b'\n');
    let too_large = write_blob(&source, &contents)?;
    git(&source, &["tag", "exact-limit", &at_limit])?;
    git(&source, &["tag", "over-limit", &too_large])?;
    fs::write(source.join("filesystem-only"), "/in/\n")?;
    let check = |spec: &str, diagnostic: &str| -> Result {
        let filter = format!("--filter={spec}");
        let cloned = rgit(
            root,
            &["clone", "--no-checkout", &filter, "./source", "refused"],
        )?;
        assert!(!cloned.status.success(), "{spec}");
        assert!(
            String::from_utf8_lossy(&cloned.stderr).contains(diagnostic),
            "{spec}: {cloned:?}"
        );
        assert!(!root.join("refused").exists(), "{spec}");
        Ok(())
    };
    for invalid in [
        "combine:",
        "combine:blob:none+bogus",
        "combine:sparse:oid=abc%2",
        "combine:sparse:oid=a+sparse:oid=b",
        "sparse:oid=",
        "sparse:path=filesystem-only",
        "combine:sparse:oid=abc%0a",
        "combine:sparse:oid=abc def",
    ] {
        check(invalid, "malformed partial clone filter")?;
    }
    check("sparse:oid=filesystem-only", "unable to access sparse blob")?;
    check(
        "sparse:oid=HEAD:filesystem-only",
        "unable to access sparse blob",
    )?;
    check("sparse:oid=HEAD", "unable to parse sparse filter data")?;
    check(
        "sparse:oid=over-limit",
        "unable to parse sparse filter data",
    )?;
    git(&source, &["repack", "-ad"])?;
    git(&source, &["prune-packed"])?;
    check(
        "sparse:oid=over-limit",
        "unable to parse sparse filter data",
    )?;
    git(&source, &["tag", "-d", "exact-limit", "over-limit"])?;
    run(
        root,
        &[
            "clone",
            "--no-checkout",
            &format!("--filter=sparse:oid={at_limit}"),
            "./source",
            "accepted",
        ],
    )?;
    Ok(())
}
