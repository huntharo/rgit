//! PWR-598: clean-room degenerate audit of the upstream `t0000`-`t9999`
//! priority matrix, Batch 2 (cases 51-100). Each test is an independent
//! black-box comparison of rgit with the installed C Git on fresh fixtures,
//! tagged with the upstream suite it mirrors (`upstream=tXXXX`). The ledger in
//! `docs/upstream-test-matrix.md` classifies every case. Fixtures are built
//! only from public Git behavior; no upstream test source was read.
#![forbid(unsafe_code)]

#[allow(unused_imports)]
use crate::support;

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use support::{Result, git, git_command};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tool {
    Git,
    Rgit,
}

const TOOLS: [Tool; 2] = [Tool::Git, Tool::Rgit];
const BACKENDS: [&str; 2] = ["files", "reftable"];

fn command(tool: Tool, root: &Path) -> Command {
    match tool {
        Tool::Git => git_command(root),
        Tool::Rgit => {
            let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
            command
                .arg("-C")
                .arg(root)
                .current_dir(root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
                .env_remove("GIT_CONFIG_COUNT")
                .env_remove("GIT_CONFIG_PARAMETERS")
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
                .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
                .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE");
            command
        }
    }
}

fn run(tool: Tool, root: &Path, args: &[&str]) -> Result<Output> {
    let mut cmd = command(tool, root);
    cmd.args(args);
    support::run_rgit_or_spawn(&mut cmd, &[])
}

fn run_input(tool: Tool, root: &Path, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut cmd = command(tool, root);
    cmd.args(args);
    if support::can_run_in_process(&cmd) {
        return support::in_process(&cmd, input);
    }
    pipe(&mut cmd, input)
}

fn pipe(command: &mut Command, input: &[u8]) -> Result<Output> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // A server may stop reading early on malformed input.
    let _ = child.stdin.take().ok_or("stdin")?.write_all(input);
    Ok(child.wait_with_output()?)
}

fn text(output: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn git_out(root: &Path, args: &[&str]) -> Result<String> {
    Ok(stdout(&git(root, args)?))
}

fn init_with(root: &Path, args: &[&str]) -> Result {
    fs::create_dir_all(root)?;
    let mut init = vec!["init", "-q", "-b", "main"];
    init.extend_from_slice(args);
    git(root, &init)?;
    // rgit reads its identity from the repository, not the test env.
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    git(root, &["config", "gc.auto", "0"])?;
    git(root, &["config", "maintenance.auto", "false"])?;
    Ok(())
}

fn init(root: &Path) -> Result {
    init_with(root, &[])
}

fn write(root: &Path, name: &str, contents: &str) -> Result {
    let path = root.join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, contents)?;
    Ok(())
}

fn commit_file(root: &Path, name: &str, contents: &str, subject: &str) -> Result {
    write(root, name, contents)?;
    git(root, &["add", "--", name])?;
    git(root, &["commit", "-q", "-m", subject])?;
    Ok(())
}

/// Commit everything staged with an explicit author and date.
fn commit_as(root: &Path, author: &str, date: &str, subject: &str) -> Result {
    let output = git_command(root)
        .env("GIT_AUTHOR_NAME", author)
        .env(
            "GIT_AUTHOR_EMAIL",
            format!("{}@example.invalid", author.to_lowercase()),
        )
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .args(["commit", "-q", "-a", "-m", subject])
        .output()?;
    assert!(output.status.success(), "{}", text(&output));
    Ok(())
}

fn rev(root: &Path, name: &str) -> Result<String> {
    Ok(git_out(root, &["rev-parse", name])?.trim_end().to_owned())
}

/// One fixture per tool, built identically; fixed dates make the object IDs
/// identical across the two.
fn twins(build: impl Fn(&Path) -> Result) -> Result<(tempfile::TempDir, tempfile::TempDir)> {
    let expected = tempfile::tempdir()?;
    let actual = tempfile::tempdir()?;
    build(expected.path())?;
    build(actual.path())?;
    Ok((expected, actual))
}

/// Refs, porcelain status, index stages and HEAD, all read by C Git.
fn snapshot(root: &Path) -> Result<String> {
    let mut out = String::new();
    for args in [
        &["for-each-ref", "--format=%(refname) %(objectname)"][..],
        &["status", "--porcelain=v1", "-uall"],
        &["ls-files", "-s"],
        &["rev-parse", "-q", "--verify", "HEAD"],
    ] {
        out += &stdout(&git_command(root).args(args).output()?);
    }
    Ok(out)
}

/// Worktree files (and symlink targets) outside `.git`, sorted by path.
fn tree_bytes(root: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            let name = path
                .strip_prefix(root)?
                .to_string_lossy()
                .replace('\\', "/");
            if name == ".git" || name.starts_with(".git/") || name == "no-global-config" {
                continue;
            }
            let kind = fs::symlink_metadata(&path)?.file_type();
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_symlink() {
                files.push((
                    name,
                    fs::read_link(&path)?.into_os_string().into_encoded_bytes(),
                ));
            } else {
                files.push((name, fs::read(&path)?));
            }
        }
    }
    files.sort();
    Ok(files)
}

/// Run `args` with C Git in `expected` and rgit in `actual`, then require
/// the same success, refs, status, index and worktree files.
fn same_outcome(expected: &Path, actual: &Path, args: &[&str]) -> Result<(Output, Output)> {
    let want = run(Tool::Git, expected, args)?;
    let got = run(Tool::Rgit, actual, args)?;
    assert_eq!(
        want.status.success(),
        got.status.success(),
        "{args:?}\ngit: {}\nrgit: {}",
        text(&want),
        text(&got)
    );
    assert_eq!(
        snapshot(actual)?,
        snapshot(expected)?,
        "{args:?}: {}",
        text(&got)
    );
    assert_eq!(tree_bytes(actual)?, tree_bytes(expected)?, "{args:?}");
    Ok((want, got))
}

/// Every reflog line under a Git directory as `ref: old new message`.
fn reflogs(git_dir: &Path) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    let logs = git_dir.join("logs");
    if !logs.exists() {
        return Ok(lines);
    }
    let mut pending = vec![logs.clone()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let name = path
                .strip_prefix(&logs)?
                .to_string_lossy()
                .replace('\\', "/");
            for line in fs::read_to_string(&path)?.lines() {
                let (head, message) = line.split_once('\t').unwrap_or((line, ""));
                let mut fields = head.split(' ');
                let (old, new) = (fields.next().unwrap_or(""), fields.next().unwrap_or(""));
                lines.push(format!("{name}: {old} {new} {message}"));
            }
        }
    }
    lines.sort();
    Ok(lines)
}

fn path_arg(path: &Path) -> &str {
    // Temporary paths are UTF-8; an empty operand would make the test fail.
    path.to_str().unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Transport and protocol (cases 51-60)
// ---------------------------------------------------------------------------

/// A bare receiver logging every update, and a client whose `main` has
/// diverged from the receiver's.
fn push_fixture(root: &Path) -> Result<(PathBuf, PathBuf)> {
    let receiver = root.join("recv.git");
    let client = root.join("client");
    fs::create_dir_all(&receiver)?;
    git(&receiver, &["init", "-q", "--bare"])?;
    git(&receiver, &["config", "core.logAllRefUpdates", "true"])?;
    init(&client)?;
    commit_file(&client, "f", "1", "one")?;
    commit_file(&client, "f", "2", "two")?;
    let url = path_arg(&receiver);
    git(
        &client,
        &[
            "push",
            "-q",
            url,
            "main",
            "main:old",
            "main:keep",
            "main:refs/heads/del",
            "HEAD~1:refs/heads/behind",
        ],
    )?;
    git(&client, &["reset", "-q", "--hard", "HEAD~1"])?;
    commit_file(&client, "g", "3", "diverge")?;
    Ok((receiver, client))
}

// upstream=t5516
#[test]
fn push_refspec_forms_update_receiver_refs_and_reflogs_like_c_git() -> Result {
    for spec in [
        &["main"][..],
        &["+main"],
        &["main:old"],
        &["+main:old"],
        &[":del"],
        &["HEAD:refs/heads/new"],
        &["main:refs/tags/t1"],
        &["main", "main:behind"],
        &["main:behind", "+main:keep"],
        &["--force", "main"],
        &["main~1:refs/heads/x"],
    ] {
        let mut outcomes = Vec::new();
        for tool in TOOLS {
            let root = tempfile::tempdir()?;
            let (receiver, client) = push_fixture(root.path())?;
            let mut args = vec!["push", path_arg(&receiver)];
            args.extend_from_slice(spec);
            let output = run(tool, &client, &args)?;
            outcomes.push((
                output.status.success(),
                git_out(
                    &receiver,
                    &["for-each-ref", "--format=%(refname) %(objectname)"],
                )?,
                reflogs(&receiver)?,
                text(&output),
            ));
        }
        let (want, got) = (&outcomes[0], &outcomes[1]);
        assert_eq!(got.0, want.0, "{spec:?}\ngit: {}\nrgit: {}", want.3, got.3);
        assert_eq!(got.1, want.1, "{spec:?} receiver refs: {}", got.3);
        assert_eq!(got.2, want.2, "{spec:?} receiver reflogs: {}", got.3);
    }
    Ok(())
}

// upstream=t5538
#[test]
fn shallow_client_pushes_to_full_and_empty_receivers_like_c_git() -> Result {
    let source = tempfile::tempdir()?;
    init(source.path())?;
    for i in 1..=4 {
        commit_file(source.path(), "f", &i.to_string(), &format!("c{i}"))?;
    }
    let url = format!("file://{}", path_arg(source.path()).replace('\\', "/"));
    let mut outcomes = Vec::new();
    for tool in TOOLS {
        let root = tempfile::tempdir()?;
        let full = root.path().join("full.git");
        let empty = root.path().join("empty.git");
        let client = root.path().join("client");
        git(
            root.path(),
            &[
                "clone",
                "-q",
                "--bare",
                path_arg(source.path()),
                path_arg(&full),
            ],
        )?;
        fs::create_dir_all(&empty)?;
        git(&empty, &["init", "-q", "--bare"])?;
        git(
            root.path(),
            &["clone", "-q", "--depth", "1", &url, path_arg(&client)],
        )?;
        git(&client, &["config", "user.name", "Test"])?;
        git(&client, &["config", "user.email", "test@example.invalid"])?;
        commit_file(&client, "g", "x", "add")?;
        assert!(client.join(".git/shallow").exists());
        let to_full = run(tool, &client, &["push", path_arg(&full), "main"])?;
        let to_empty = run(tool, &client, &["push", path_arg(&empty), "main"])?;
        assert!(to_full.status.success(), "{tool:?}: {}", text(&to_full));
        assert!(!to_empty.status.success(), "{tool:?}: {}", text(&to_empty));
        assert!(!empty.join("shallow").exists(), "{tool:?}");
        outcomes.push((
            git_out(&full, &["for-each-ref"])?,
            git_out(&empty, &["for-each-ref"])?,
            stderr(&to_empty),
        ));
    }
    assert_eq!(outcomes[1].0, outcomes[0].0);
    assert_eq!(outcomes[1].1, "");
    assert_eq!(outcomes[0].1, "");
    // The refusal names the absent object by its hexadecimal ID, not by
    // escaped raw bytes.
    let refusal = &outcomes[1].2;
    assert!(!refusal.contains("\\x"), "{refusal}");
    if let Some((_, rest)) = refusal.split_once("missing object ") {
        let id: String = rest.chars().take_while(char::is_ascii_hexdigit).collect();
        assert_eq!(id.len(), 40, "{refusal}");
    }
    Ok(())
}

// upstream=t5543
#[test]
fn atomic_push_rejection_keeps_valid_siblings_unchanged_like_c_git() -> Result {
    for atomic in [true, false] {
        let mut outcomes = Vec::new();
        for tool in TOOLS {
            let root = tempfile::tempdir()?;
            let (receiver, client) = push_fixture(root.path())?;
            // `behind` fast-forwards and `fresh` is new; `main` does not
            // fast-forward.
            git(&client, &["branch", "fresh"])?;
            let mut args = vec!["push"];
            if atomic {
                args.push("--atomic");
            }
            args.extend([path_arg(&receiver), "main:behind", "fresh", "main"]);
            let output = run(tool, &client, &args)?;
            assert!(!output.status.success(), "{tool:?}: {}", text(&output));
            outcomes.push(git_out(
                &receiver,
                &["for-each-ref", "--format=%(refname) %(objectname)"],
            )?);
        }
        assert_eq!(outcomes[1], outcomes[0], "atomic={atomic}");
        assert_eq!(outcomes[0].contains("refs/heads/fresh"), !atomic);
    }
    Ok(())
}

fn upload_pack(tool: Tool, repo: &Path, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut command = match tool {
        Tool::Git => {
            let mut command = git_command(repo);
            command.arg("upload-pack");
            command
        }
        Tool::Rgit => {
            let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
            command
                .current_dir(repo)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", repo.join("no-global-config"))
                .arg("upload-pack");
            command
        }
    };
    command
        .env("GIT_PROTOCOL", "version=2")
        .args(args)
        .arg(repo);
    pipe(&mut command, input)
}

fn pkt(line: &str) -> Vec<u8> {
    let mut out = format!("{:04x}", line.len() + 4).into_bytes();
    out.extend_from_slice(line.as_bytes());
    out
}

fn packets(parts: &[&str]) -> Vec<u8> {
    parts
        .iter()
        .flat_map(|part| match *part {
            "0000" | "0001" | "0002" => part.as_bytes().to_vec(),
            line => pkt(line),
        })
        .collect()
}

// upstream=t5702 upstream=t5703 upstream=t5704 upstream=t5710
#[test]
fn protocol_v2_commands_capabilities_and_malformed_records_match_c_git() -> Result {
    let repo = tempfile::tempdir()?;
    init(repo.path())?;
    commit_file(repo.path(), "f", "1", "one")?;
    git(repo.path(), &["branch", "other"])?;
    let main = rev(repo.path(), "main")?;

    // ls-refs and fetch are distinct commands with their own framing.
    let ls_refs = packets(&[
        "command=ls-refs\n",
        "object-format=sha1\n",
        "0001",
        "ref-prefix refs/heads/\n",
        "0000",
    ]);
    let listed: Vec<_> = TOOLS
        .iter()
        .map(|&tool| upload_pack(tool, repo.path(), &["--stateless-rpc"], &ls_refs))
        .collect::<Result<_>>()?;
    assert!(listed[0].status.success() && listed[1].status.success());
    assert_eq!(listed[1].stdout, listed[0].stdout, "{}", text(&listed[1]));
    let want = format!("want {main}\n");
    let fetch = packets(&[
        "command=fetch\n",
        "object-format=sha1\n",
        "0001",
        &want,
        "done\n",
        "0000",
    ]);
    for tool in TOOLS {
        let output = upload_pack(tool, repo.path(), &["--stateless-rpc"], &fetch)?;
        assert!(output.status.success(), "{tool:?}: {}", text(&output));
        assert!(
            output.stdout.windows(9).any(|w| w == b"packfile\n"),
            "{tool:?}"
        );
    }

    // Malformed or unexpected records fail without a response.
    let unknown = format!("want {}\n", "1".repeat(40));
    for (name, input) in [
        ("bad length", b"zzzzcommand=fetch\n".to_vec()),
        (
            "unknown command",
            packets(&["command=frobnicate\n", "0000"]),
        ),
        (
            "argument without delimiter",
            packets(&["command=fetch\n", &want, "done\n", "0000"]),
        ),
        (
            "unknown ls-refs argument",
            packets(&["command=ls-refs\n", "0001", "bogus-arg\n", "0000"]),
        ),
        (
            "response end from a client",
            packets(&["command=ls-refs\n", "0002"]),
        ),
        (
            "unknown want",
            packets(&[
                "command=fetch\n",
                "object-format=sha1\n",
                "0001",
                &unknown,
                "done\n",
                "0000",
            ]),
        ),
        // ref-in-want is not advertised, so want-ref is not admitted.
        (
            "unadvertised want-ref",
            packets(&[
                "command=fetch\n",
                "object-format=sha1\n",
                "0001",
                "want-ref refs/heads/other\n",
                "done\n",
                "0000",
            ]),
        ),
    ] {
        let want = upload_pack(Tool::Git, repo.path(), &["--stateless-rpc"], &input)?;
        let got = upload_pack(Tool::Rgit, repo.path(), &["--stateless-rpc"], &input)?;
        assert!(!want.status.success(), "{name}: git {}", text(&want));
        assert!(!got.status.success(), "{name}: rgit {}", text(&got));
        assert!(
            !got.stdout.windows(9).any(|w| w == b"packfile\n"),
            "{name}: {}",
            text(&got)
        );
    }

    // Compare the configured capabilities independently of the agent string.
    git(
        repo.path(),
        &["config", "uploadpack.allowRefInWant", "true"],
    )?;
    git(repo.path(), &["config", "promisor.advertise", "true"])?;
    git(
        repo.path(),
        &[
            "config",
            "remote.lop.url",
            "https://example.invalid/lop.git",
        ],
    )?;
    git(repo.path(), &["config", "remote.lop.promisor", "true"])?;
    let advertise = ["--advertise-refs", "--stateless-rpc"];
    for tool in TOOLS {
        let output = upload_pack(tool, repo.path(), &advertise, b"")?;
        assert!(output.status.success(), "{tool:?}: {}", text(&output));
        let advertised = stdout(&output);
        assert!(
            advertised.lines().any(|line| {
                line.get(4..)
                    .and_then(|line| line.strip_prefix("fetch="))
                    .is_some_and(|features| features.split(' ').any(|f| f == "ref-in-want"))
            }),
            "{tool:?}: {advertised}"
        );
        assert!(
            advertised.lines().any(|line| {
                line.get(4..)
                    == Some("promisor-remote=name=lop,url=https://example.invalid/lop.git")
            }),
            "{tool:?}: {advertised}"
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Revision walking and merge (cases 61-70)
// ---------------------------------------------------------------------------

/// Branching and merging history with a distinct date for every commit.
fn merge_history(root: &Path) -> Result {
    init(root)?;
    let mut day = 1;
    let mut step = |name: &str| -> Result {
        write(root, name, name)?;
        git(root, &["add", "--", name])?;
        commit_as(root, "Test", &format!("2026-01-{day:02}T00:00:00Z"), name)?;
        day += 1;
        Ok(())
    };
    for name in ["a1", "a2", "a3", "a4", "a5"] {
        step(name)?;
    }
    git(root, &["checkout", "-q", "-b", "side", "HEAD~3"])?;
    for name in ["b1", "b2", "b3", "b4", "b5", "b6"] {
        step(name)?;
    }
    git(root, &["checkout", "-q", "main"])?;
    let output = git_command(root)
        .env("GIT_COMMITTER_DATE", "2026-01-20T00:00:00Z")
        .args(["merge", "-q", "--no-edit", "side"])
        .output()?;
    assert!(output.status.success(), "{}", text(&output));
    for name in ["c1", "c2", "c3"] {
        step(name)?;
    }
    Ok(())
}

// upstream=t6002
#[test]
fn bisect_start_selects_the_commit_rev_list_bisect_selects() -> Result {
    for good in ["main~4", "side~3", "main~1", "side", "side~5"] {
        let repo = tempfile::tempdir()?;
        merge_history(repo.path())?;
        let exclude = format!("^{good}");
        let args = ["rev-list", "--bisect", "HEAD", &exclude];
        let want = git_out(repo.path(), &args)?;
        let selected = run(Tool::Rgit, repo.path(), &args)?;
        assert!(selected.status.success(), "{good}: {}", text(&selected));
        assert_eq!(stdout(&selected), want, "good={good}");
        let output = run(Tool::Rgit, repo.path(), &["bisect", "start", "HEAD", good])?;
        assert!(output.status.success(), "{good}: {}", text(&output));
        assert_eq!(rev(repo.path(), "HEAD")?, want.trim_end(), "good={good}");
        // The active bisection supplies the good and bad refs.
        support::same(repo.path(), &["rev-list", "--bisect", "main"])?;
    }
    Ok(())
}

// upstream=t6012
#[test]
fn default_history_simplification_keeps_surviving_changes_like_c_git() -> Result {
    let (expected, actual) = twins(|root| {
        init(root)?;
        commit_file(root, "f", "1", "base")?;
        commit_file(root, "g", "g1", "g1")?;
        git(root, &["checkout", "-q", "-b", "side"])?;
        commit_file(root, "f", "2", "side-f")?;
        commit_file(root, "h", "h", "h")?;
        git(root, &["checkout", "-q", "main"])?;
        commit_file(root, "g", "g2", "g2")?;
        // The merge keeps main's f, so side's change to f is excluded.
        git(root, &["merge", "-q", "--no-edit", "-s", "ours", "side"])?;
        commit_file(root, "f", "3", "main-f")?;
        Ok(())
    })?;
    for args in [
        &["log", "--format=%s", "--", "f"][..],
        &["log", "--format=%s", "--first-parent", "--", "f"],
        &[
            "log",
            "--format=%s",
            "--ancestry-path",
            "main~2..HEAD",
            "--",
            "f",
        ],
        &["log", "--format=%s", "--", "h"],
        &["log", "--format=%s", "--", "f", "h"],
    ] {
        let want = run(Tool::Git, expected.path(), args)?;
        let got = run(Tool::Rgit, actual.path(), args)?;
        assert!(got.status.success(), "{args:?}: {}", text(&got));
        assert_eq!(stdout(&got), stdout(&want), "{args:?}");
    }
    for mode in [
        "--full-history",
        "--simplify-merges",
        "--simplify-by-decoration",
    ] {
        for args in [
            ["log", "--format=%H", mode, "--", "f"],
            ["rev-list", mode, "HEAD", "--", "f"],
        ] {
            let want = git(expected.path(), &args)?;
            let got = run(Tool::Rgit, actual.path(), &args)?;
            assert!(got.status.success(), "{args:?}: {}", text(&got));
            assert_eq!(stdout(&got), stdout(&want), "{args:?}");
        }
    }
    let args = ["log", "--format=%H", "--show-pulls", "--", "f"];
    let want = git(expected.path(), &args)?;
    let got = run(Tool::Rgit, actual.path(), &args)?;
    assert!(got.status.success(), "{}", text(&got));
    assert_eq!(stdout(&got), stdout(&want));
    Ok(())
}

// upstream=t6112
#[test]
fn rev_list_object_filters_and_their_composition_match_c_git() -> Result {
    let (expected, actual) = twins(|root| {
        init(root)?;
        commit_file(root, "small", "s", "base")?;
        write(root, "d/big", &"0".repeat(300))?;
        write(root, "d/e/leaf", "x\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-q", "-m", "two"])?;
        git(root, &["tag", "-a", "-m", "t", "v1"])?;
        Ok(())
    })?;
    for filters in [
        &["--filter=blob:none"][..],
        &["--filter=object:type=blob"],
        &["--filter=blob:limit=100"],
        &["--filter=blob:limit=1k"],
        &["--filter=tree:0"],
        &["--filter=tree:1"],
        &["--filter=tree:2"],
        &["--filter=combine:blob:none+tree:1"],
        &["--filter=sparse:oid=HEAD:small"],
        // Repeated filters combine.
        &["--filter=blob:none", "--filter=tree:1"],
        &["--filter=blob:limit=100", "--filter=tree:2"],
        &["--filter=tree:2", "--filter=combine:blob:none+tree:3"],
        &["--filter=blob:none", "--missing=print"],
        &["--filter=bogus"],
        &["--filter=combine:"],
        &["--filter=blob:limit=x"],
        &["--filter=blob:none", "--filter=bogus"],
    ] {
        let mut args = vec!["rev-list", "--objects"];
        args.extend_from_slice(filters);
        args.push("v1");
        let want = run(Tool::Git, expected.path(), &args)?;
        let got = run(Tool::Rgit, actual.path(), &args)?;
        assert_eq!(
            got.status.success(),
            want.status.success(),
            "{args:?}: {}",
            text(&got)
        );
        assert_eq!(stdout(&got), stdout(&want), "{args:?}");
    }
    // Omitted-object reporting matches C Git (exact emitted lines + omitted OID set).
    let args = [
        "rev-list",
        "--objects",
        "--filter=blob:none",
        "--filter-print-omitted",
        "v1",
    ];
    let want = run(Tool::Git, expected.path(), &args)?;
    let got = run(Tool::Rgit, actual.path(), &args)?;
    assert_eq!(
        got.status.success(),
        want.status.success(),
        "{args:?}: {}",
        text(&got)
    );
    fn split_omitted(out: &str) -> (Vec<&str>, std::collections::BTreeSet<&str>) {
        let mut emitted = Vec::new();
        let mut omitted = std::collections::BTreeSet::new();
        for line in out.lines() {
            if let Some(oid) = line.strip_prefix('~') {
                omitted.insert(oid);
            } else {
                emitted.push(line);
            }
        }
        (emitted, omitted)
    }
    let want_out = stdout(&want);
    let got_out = stdout(&got);
    let (want_emit, want_omit) = split_omitted(&want_out);
    let (got_emit, got_omit) = split_omitted(&got_out);
    assert_eq!(got_emit, want_emit, "{args:?} emitted");
    assert_eq!(got_omit, want_omit, "{args:?} omitted");
    Ok(())
}

// upstream=t6401
#[test]
fn criss_cross_merges_list_both_bases_and_refuse_before_writing() -> Result {
    let (expected, actual) = twins(|root| {
        init(root)?;
        write(root, "f", "1\n2\n3\n4\n5\n6\n7\n8\n9\n")?;
        git(root, &["add", "f"])?;
        commit_as(root, "Test", "2026-01-01T00:00:00Z", "base")?;
        git(root, &["branch", "b"])?;
        write(root, "f", "1\n2a\n3\n4\n5\n6\n7\n8\n9\n")?;
        commit_as(root, "Test", "2026-01-02T00:00:00Z", "A1")?;
        git(root, &["branch", "a1"])?;
        git(root, &["checkout", "-q", "b"])?;
        write(root, "f", "1\n2\n3\n4\n5\n6\n7\n8b\n9\n")?;
        commit_as(root, "Test", "2026-01-03T00:00:00Z", "B1")?;
        git(root, &["checkout", "-q", "main"])?;
        git(root, &["merge", "-q", "--no-edit", "b"])?;
        git(root, &["checkout", "-q", "b"])?;
        git(root, &["merge", "-q", "--no-edit", "a1"])?;
        write(root, "f", "1\n2a\n3\n4\n5\n6\n7\n8b\n9b\n")?;
        commit_as(root, "Test", "2026-01-04T00:00:00Z", "B2")?;
        git(root, &["checkout", "-q", "main"])?;
        write(root, "f", "1\n2a\n3\n4\n5main\n6\n7\n8b\n9\n")?;
        commit_as(root, "Test", "2026-01-05T00:00:00Z", "A2")?;
        Ok(())
    })?;
    let (expected, actual) = (expected.path(), actual.path());
    let bases = same_output(expected, actual, &["merge-base", "--all", "main", "b"])?;
    assert!(bases.status.success(), "{}", text(&bases));
    assert_eq!(stdout(&bases).lines().count(), 2);
    let before = snapshot(actual)?;
    let tree = same_output(
        expected,
        actual,
        &["merge-tree", "--write-tree", "main", "b"],
    )?;
    assert!(tree.status.success(), "{}", text(&tree));
    assert_eq!(snapshot(actual)?, before);
    let (merged, _) = same_outcome(expected, actual, &["merge", "-m", "combine", "b"])?;
    assert!(merged.status.success(), "{}", text(&merged));
    assert_eq!(rev(actual, "HEAD^{tree}")?, stdout(&tree).trim());
    Ok(())
}

// upstream=t6415
#[cfg(unix)]
#[test]
fn directory_replaced_by_a_symlink_merges_like_c_git() -> Result {
    for (modify, label) in [(true, "modify"), (false, "add")] {
        for reverse in [false, true] {
            let (expected, actual) = twins(|root| {
                init(root)?;
                write(root, "d/file", "one\n")?;
                write(root, "e/file", "two\n")?;
                git(root, &["add", "."])?;
                git(root, &["commit", "-q", "-m", "base"])?;
                git(root, &["branch", "b"])?;
                git(root, &["rm", "-rq", "d"])?;
                std::os::unix::fs::symlink("e", root.join("d"))?;
                git(root, &["add", "d"])?;
                git(root, &["commit", "-q", "-m", "link"])?;
                git(root, &["checkout", "-q", "b"])?;
                if modify {
                    write(root, "d/file", "changed\n")?;
                } else {
                    write(root, "d/new", "new\n")?;
                }
                git(root, &["add", "d"])?;
                git(root, &["commit", "-q", "-m", label])?;
                if !reverse {
                    git(root, &["checkout", "-q", "main"])?;
                }
                Ok(())
            })?;
            let target = if reverse { "main" } else { "b" };
            let (want, _) = same_outcome(expected.path(), actual.path(), &["merge", target])?;
            assert!(!want.status.success(), "{label} {reverse}: {}", text(&want));
            // Nothing is written through the symlink into its target.
            assert_eq!(fs::read(actual.path().join("e/file"))?, b"two\n");
        }
    }
    Ok(())
}

// upstream=t6423
#[test]
fn directory_rename_merges_follow_the_configured_policy_like_c_git() -> Result {
    for policy in [None, Some("conflict"), Some("true"), Some("false")] {
        let (expected, actual) = twins(|root| {
            init(root)?;
            for name in ["a", "b", "c"] {
                write(
                    root,
                    &format!("old/{name}"),
                    &format!("content {name} long enough to be similar\n"),
                )?;
            }
            git(root, &["add", "."])?;
            git(root, &["commit", "-q", "-m", "base"])?;
            git(root, &["branch", "b"])?;
            git(root, &["mv", "old", "new"])?;
            git(root, &["commit", "-q", "-m", "rename"])?;
            git(root, &["checkout", "-q", "b"])?;
            commit_file(root, "old/d", "brand new file\n", "add")?;
            git(root, &["checkout", "-q", "main"])?;
            if let Some(policy) = policy {
                git(root, &["config", "merge.directoryRenames", policy])?;
            }
            Ok(())
        })?;
        for args in [
            &["merge-tree", "--write-tree", "main", "b"][..],
            &["merge-tree", "--write-tree", "b", "main"],
            &[
                "merge-tree",
                "--write-tree",
                "-z",
                "--messages",
                "main",
                "b",
            ],
            &["merge-tree", "--write-tree", "--name-only", "main", "b"],
        ] {
            let want = run(Tool::Git, expected.path(), args)?;
            let got = run(Tool::Rgit, actual.path(), args)?;
            assert_eq!(
                got.status.code(),
                want.status.code(),
                "{policy:?} {args:?}: {}",
                text(&got)
            );
            assert_eq!(stdout(&got), stdout(&want), "{policy:?} {args:?}");
        }
        same_outcome(expected.path(), actual.path(), &["merge", "b"])?;
    }
    Ok(())
}

/// `main` and `b` diverge from a base holding `a`, `unrelated` and `s`; `b`
/// changes `a` and adds `incoming`, `main` changes `s`.
fn integration_fixture(root: &Path, fast_forward: bool) -> Result {
    init(root)?;
    write(root, "a", "a\n")?;
    write(root, "unrelated", "u\n")?;
    write(root, "s", "s\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-q", "-m", "base"])?;
    git(root, &["branch", "b"])?;
    git(root, &["checkout", "-q", "b"])?;
    write(root, "a", "a2\n")?;
    write(root, "incoming", "new\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-q", "-m", "theirs"])?;
    git(root, &["checkout", "-q", "main"])?;
    if !fast_forward {
        commit_file(root, "s", "s2\n", "ours")?;
    }
    Ok(())
}

// upstream=t6424
#[test]
fn staged_and_unstaged_changes_around_a_merge_are_protected() -> Result {
    for fast_forward in [false, true] {
        for (path, contents, stage) in [
            ("unrelated", "u2\n", true),
            ("a", "a3\n", true),
            ("a", "a3\n", false),
        ] {
            let (expected, actual) = twins(|root| {
                integration_fixture(root, fast_forward)?;
                write(root, path, contents)?;
                if stage {
                    git(root, &["add", path])?;
                }
                Ok(())
            })?;
            let before = snapshot(actual.path())?;
            let (want, got) = same_outcome(expected.path(), actual.path(), &["merge", "b"])?;
            let label = format!("ff={fast_forward} {path} staged={stage}");
            let succeeds = fast_forward && path == "unrelated";
            assert_eq!(want.status.success(), succeeds, "{label}: {}", text(&want));
            assert_eq!(fs::read_to_string(actual.path().join(path))?, contents);
            if succeeds {
                assert_eq!(rev(actual.path(), "HEAD")?, rev(actual.path(), "b")?);
                assert_eq!(git_out(actual.path(), &["show", ":unrelated"])?, contents);
            } else {
                assert!(!got.status.success(), "{label}: {}", text(&got));
                assert_eq!(snapshot(actual.path())?, before, "{label}");
            }
        }
    }
    Ok(())
}

// upstream=t6428
#[test]
fn conflicts_outside_the_sparse_cone_are_materialized_like_c_git() -> Result {
    let (expected, actual) = twins(|root| {
        init(root)?;
        write(root, "in/f", "1\n")?;
        write(root, "out/g", "1\n")?;
        write(root, "out/h", "1\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-q", "-m", "base"])?;
        git(root, &["branch", "b"])?;
        write(root, "out/g", "main\n")?;
        write(root, "out/h", "m\n")?;
        git(root, &["commit", "-q", "-a", "-m", "ours"])?;
        git(root, &["checkout", "-q", "b"])?;
        write(root, "out/g", "side\n")?;
        write(root, "in/f", "2\n")?;
        git(root, &["commit", "-q", "-a", "-m", "theirs"])?;
        git(root, &["checkout", "-q", "main"])?;
        git(root, &["sparse-checkout", "set", "in"])?;
        Ok(())
    })?;
    let (want, _) = same_outcome(expected.path(), actual.path(), &["merge", "b"])?;
    assert!(!want.status.success());
    let flags = |root: &Path| git_out(root, &["ls-files", "-t"]);
    assert_eq!(flags(actual.path())?, flags(expected.path())?);
    assert!(actual.path().join("out/g").exists());
    assert!(!actual.path().join("out/h").exists());
    Ok(())
}

// upstream=t6436
#[test]
fn local_files_an_incoming_merge_would_overwrite_are_protected() -> Result {
    for fast_forward in [false, true] {
        for ignored in [false, true] {
            let (expected, actual) = twins(|root| {
                integration_fixture(root, fast_forward)?;
                if ignored {
                    write(root, ".git/info/exclude", "incoming\n")?;
                }
                write(root, "incoming", "local\n")
            })?;
            let want = run(Tool::Git, expected.path(), &["merge", "b"])?;
            let before = snapshot(actual.path())?;
            let got = run(Tool::Rgit, actual.path(), &["merge", "b"])?;
            let label = format!("ff={fast_forward} ignored={ignored}");
            assert!(!got.status.success(), "{label}: {}", text(&got));
            assert_eq!(snapshot(actual.path())?, before, "{label}");
            assert_eq!(
                fs::read_to_string(actual.path().join("incoming"))?,
                "local\n"
            );
            // C Git treats an ignored file as expendable; rgit refuses
            // (documented).
            assert_eq!(want.status.success(), ignored, "{label}: {}", text(&want));
            if !ignored {
                assert_eq!(
                    fs::read_to_string(expected.path().join("incoming"))?,
                    "local\n"
                );
            }
        }
    }
    Ok(())
}

// upstream=t7602
#[test]
fn octopus_merges_reduce_parents_by_reachability_like_c_git() -> Result {
    let build = |root: &Path| -> Result {
        init(root)?;
        commit_file(root, "base", "base\n", "base")?;
        for i in 1..=33 {
            git(root, &["checkout", "-q", "-b", &format!("h{i}"), "main"])?;
            commit_file(root, &format!("f{i}"), &format!("{i}\n"), &format!("h{i}"))?;
        }
        git(root, &["checkout", "-q", "-b", "h34", "h3"])?;
        commit_file(root, "f34", "34\n", "h34")?;
        git(root, &["checkout", "-q", "main"])?;
        Ok(())
    };
    let heads = |range: std::ops::RangeInclusive<usize>| -> Vec<String> {
        range.map(|i| format!("h{i}")).collect()
    };
    let many = heads(1..=32);
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    for targets in [
        many.as_slice(),
        &["h3", "h34", "h1"],
        &["h1", "main", "h2"],
        &["h1", "h1", "h2"],
        &["--no-ff", "h3", "h34"],
    ] {
        let (expected, actual) = twins(build)?;
        let mut args = vec!["merge", "-m", "oct"];
        args.extend_from_slice(targets);
        let (want, _) = same_outcome(expected.path(), actual.path(), &args)?;
        assert!(want.status.success(), "{}", text(&want));
        let parents = |root: &Path| git_out(root, &["log", "-1", "--format=%P"]);
        assert_eq!(
            parents(actual.path())?,
            parents(expected.path())?,
            "{targets:?}"
        );
    }
    // A fast-forward to the reduced head, from h3.
    let (expected, actual) = twins(|root| {
        build(root)?;
        git(root, &["checkout", "-q", "h3"]).map(drop)
    })?;
    same_outcome(
        expected.path(),
        actual.path(),
        &["merge", "-m", "oct", "h34", "h3"],
    )?;
    // More than 32 heads exceed rgit's documented limit and are refused.
    let (_, actual) = twins(build)?;
    let before = snapshot(actual.path())?;
    let mut args = vec!["merge", "-m", "oct"];
    let all = heads(1..=33);
    args.extend(all.iter().map(String::as_str));
    let output = run(Tool::Rgit, actual.path(), &args)?;
    assert!(!output.status.success(), "{}", text(&output));
    assert_eq!(snapshot(actual.path())?, before);
    Ok(())
}

// ---------------------------------------------------------------------------
// Status, commit, reset and submodule lifecycle (cases 71-80)
// ---------------------------------------------------------------------------

// upstream=t7063
#[test]
fn untracked_cache_invalidation_matches_a_fresh_scan() -> Result {
    let (expected, actual) = twins(|root| {
        init(root)?;
        git(root, &["config", "core.untrackedCache", "true"])?;
        commit_file(root, "t", "t\n", "t")?;
        write(root, "d/u1", "u\n")?;
        write(root, "d/e/x", "x\n")?;
        git(root, &["update-index", "--untracked-cache"])?;
        git(root, &["status", "--porcelain", "-uall"])?;
        // Change paths and directory metadata after the cache was filled.
        write(root, "d/u2", "n\n")?;
        fs::remove_file(root.join("d/e/x"))?;
        write(root, "d/f/y", "y\n")?;
        write(root, ".gitignore", "*.log\n")?;
        write(root, "d/a.log", "l\n")
    })?;
    for args in [
        &["status", "--porcelain", "-uall"][..],
        &["status", "--porcelain", "-unormal"],
        &["status", "--porcelain", "--ignored"],
        &["status", "--porcelain=v2", "-uall"],
    ] {
        let want = run(Tool::Git, expected.path(), args)?;
        let got = run(Tool::Rgit, actual.path(), args)?;
        assert!(got.status.success(), "{args:?}: {}", text(&got));
        assert_eq!(stdout(&got), stdout(&want), "{args:?}");
        // The cached answer equals a fresh scan without the cache.
        let fresh = git_command(expected.path())
            .args(["-c", "core.untrackedCache=false"])
            .args(args)
            .output()?;
        assert_eq!(stdout(&got), stdout(&fresh), "{args:?}");
    }
    Ok(())
}

fn submodule_source() -> Result<tempfile::TempDir> {
    let source = tempfile::tempdir()?;
    init(source.path())?;
    commit_file(source.path(), "x", "1\n", "s1")?;
    commit_file(source.path(), "x", "2\n", "s2")?;
    Ok(source)
}

fn add_submodule(root: &Path, source: &Path, path: &str) -> Result {
    git(
        root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            path_arg(source),
            path,
        ],
    )?;
    Ok(())
}

// upstream=t7064
#[test]
fn porcelain_v2_records_match_c_git_for_renames_conflicts_and_submodules() -> Result {
    let source = submodule_source()?;
    let (expected, actual) = twins(|root| {
        init(root)?;
        write(root, "ren", "line1\nline2\nline3\nline4\n")?;
        write(root, "conf", "c\n")?;
        write(root, "sp ace", "tab\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-q", "-m", "base"])?;
        add_submodule(root, source.path(), "sub")?;
        git(root, &["commit", "-q", "-m", "sub"])?;
        git(root, &["branch", "side"])?;
        commit_file(root, "conf", "m\n", "m")?;
        git(root, &["checkout", "-q", "side"])?;
        commit_file(root, "conf", "s\n", "s")?;
        git(root, &["checkout", "-q", "main"])?;
        let output = git_command(root).args(["merge", "side"]).output()?;
        assert!(!output.status.success());
        git(root, &["mv", "ren", "renamed"])?;
        git(&root.join("sub"), &["checkout", "-q", "HEAD~1"])?;
        write(root, "sub/x", "new\n")?;
        write(root, "untracked", "u\n")?;
        git(root, &["branch", "--set-upstream-to=side"])?;
        Ok(())
    })?;
    for args in [
        &["status", "--porcelain=v2", "--branch"][..],
        &["status", "--porcelain=v2", "-z", "--branch"],
        &[
            "status",
            "--porcelain=v2",
            "--untracked-files=all",
            "--ignored",
        ],
    ] {
        let want = run(Tool::Git, expected.path(), args)?;
        let got = run(Tool::Rgit, actual.path(), args)?;
        assert!(got.status.success(), "{args:?}: {}", text(&got));
        assert_eq!(stdout(&got), stdout(&want), "{args:?}");
    }
    Ok(())
}

// upstream=t7106
#[test]
fn reset_on_an_unborn_branch_empties_the_index_and_keeps_it_unborn() -> Result {
    for backend in BACKENDS {
        for mode in [
            &["reset"][..],
            &["reset", "--soft"],
            &["reset", "--mixed"],
            &["reset", "--hard"],
            &["reset", "--keep"],
        ] {
            let (expected, actual) = twins(|root| {
                init_with(root, &[&format!("--ref-format={backend}")])?;
                write(root, "a", "a\n")?;
                write(root, "b", "b\n")?;
                write(root, "d/c", "c\n")?;
                git(root, &["add", "a", "d"]).map(drop)
            })?;
            let want = run(Tool::Git, expected.path(), mode)?;
            let got = run(Tool::Rgit, actual.path(), mode)?;
            // Keep needs an existing HEAD to identify changed paths.
            let should_succeed = mode != ["reset", "--keep"];
            assert_eq!(
                want.status.success(),
                should_succeed,
                "{backend} {mode:?}: {}",
                text(&want)
            );
            assert_eq!(
                got.status.code(),
                want.status.code(),
                "{backend} {mode:?}: {}",
                text(&got)
            );
            assert_eq!(
                snapshot(actual.path())?,
                snapshot(expected.path())?,
                "{backend} {mode:?}"
            );
            // rgit leaves an emptied directory behind (as its checkout does
            // generally); the files themselves match.
            let files = |root: &Path| -> Result<Vec<String>> {
                Ok(tree_bytes(root)?
                    .into_iter()
                    .map(|(name, _)| name)
                    .collect())
            };
            assert_eq!(
                files(actual.path())?,
                files(expected.path())?,
                "{backend} {mode:?}"
            );
            assert_eq!(
                git_out(actual.path(), &["symbolic-ref", "HEAD"])?,
                "refs/heads/main\n"
            );
            let born = git_command(actual.path())
                .args(["rev-parse", "-q", "--verify", "HEAD"])
                .output()?;
            assert!(!born.status.success(), "{backend} {mode:?}: HEAD was born");
            assert!(!actual.path().join(".git/ORIG_HEAD").exists());
        }
    }
    Ok(())
}

// upstream=t7106
#[test]
fn interrupted_unborn_resets_keep_head_unborn_and_converge_on_retry() -> Result {
    let build = |root: &Path| -> Result {
        init(root)?;
        write(root, "a", "a\n")?;
        write(root, "d/c", "c\n")?;
        git(root, &["add", "a", "d"]).map(drop)
    };
    let expected = tempfile::tempdir()?;
    build(expected.path())?;
    git(expected.path(), &["reset", "--hard"])?;
    for point in [
        "reset.before-worktree",
        "reset.after-worktree",
        "reset.after-index",
    ] {
        for action in ["", ":error"] {
            let actual = tempfile::tempdir()?;
            build(actual.path())?;
            let before = git_out(actual.path(), &["ls-files", "-s"])?;
            let failed = command(Tool::Rgit, actual.path())
                .env("RGIT_FAILPOINT", format!("{point}{action}"))
                .args(["reset", "--hard"])
                .output()?;
            assert!(
                !failed.status.success(),
                "{point}{action}: {}",
                text(&failed)
            );
            // The index is wholly old or wholly new and HEAD never moved.
            let index = git_out(actual.path(), &["ls-files", "-s"])?;
            assert!(
                index == before || index.is_empty(),
                "{point}{action}: {index}"
            );
            assert!(!actual.path().join(".git/refs/heads/main").exists());
            // Clear only the interrupted writer's own locks, as the
            // documented recovery does, then retry.
            for lock in ["index.lock", "HEAD.lock"] {
                let lock = actual.path().join(".git").join(lock);
                if lock.exists() {
                    fs::remove_file(lock)?;
                }
            }
            let retried = run(Tool::Rgit, actual.path(), &["reset", "--hard"])?;
            assert!(
                retried.status.success(),
                "{point}{action}: {}",
                text(&retried)
            );
            assert_eq!(
                snapshot(actual.path())?,
                snapshot(expected.path())?,
                "{point}{action}"
            );
            let names = |root: &Path| -> Result<Vec<String>> {
                Ok(tree_bytes(root)?
                    .into_iter()
                    .map(|(name, _)| name)
                    .collect())
            };
            assert_eq!(
                names(actual.path())?,
                names(expected.path())?,
                "{point}{action}"
            );
        }
    }
    Ok(())
}

// upstream=t7112
#[test]
fn resets_across_gitlink_changes_match_c_git() -> Result {
    let source = submodule_source()?;
    let (expected, actual) = twins(|root| {
        init(root)?;
        commit_file(root, "top", "t\n", "base")?;
        add_submodule(root, source.path(), "sub")?;
        git(root, &["commit", "-q", "-m", "addsub"])?;
        git(&root.join("sub"), &["checkout", "-q", "HEAD~1"])?;
        git(root, &["add", "sub"])?;
        git(root, &["commit", "-q", "-m", "move"]).map(drop)
    })?;
    let nested = actual.path().join("sub");
    let before = (rev(&nested, "HEAD")?, tree_bytes(&nested)?);
    // Mixed reset still refuses gitlinks before any publication.
    let original = snapshot(actual.path())?;
    let mixed = run(Tool::Rgit, actual.path(), &["reset", "--mixed", "HEAD~1"])?;
    assert!(!mixed.status.success(), "{}", text(&mixed));
    assert_eq!(snapshot(actual.path())?, original);

    // Move the index forward to the second module commit and back to the
    // first. Neither nonrecursive reset should move the module checkout.
    let start = rev(expected.path(), "HEAD")?;
    for args in [
        ["reset", "--keep", "HEAD~1"],
        ["reset", "--hard", start.as_str()],
    ] {
        let want = run(Tool::Git, expected.path(), &args)?;
        let got = run(Tool::Rgit, actual.path(), &args)?;
        assert!(want.status.success(), "{args:?}: {}", text(&want));
        assert!(got.status.success(), "{args:?}: {}", text(&got));
        assert_eq!(
            snapshot(actual.path())?,
            snapshot(expected.path())?,
            "{args:?}"
        );
        assert_eq!((rev(&nested, "HEAD")?, tree_bytes(&nested)?), before);
    }
    Ok(())
}

// upstream=t7423
#[cfg(unix)]
#[test]
fn symlinks_in_submodule_and_module_paths_are_refused() -> Result {
    let source = submodule_source()?;
    let allow = ["-c", "protocol.file.allow=always"];
    for case in ["leading component", "modules directory", "submodule path"] {
        let mut outcomes = Vec::new();
        for tool in TOOLS {
            let root = tempfile::tempdir()?;
            let repo = root.path().join("repo");
            let outside = root.path().join("outside");
            fs::create_dir_all(&outside)?;
            init(&repo)?;
            commit_file(&repo, "top", "t\n", "base")?;
            let args: Vec<&str> = match case {
                "leading component" => {
                    std::os::unix::fs::symlink(&outside, repo.join("link"))?;
                    let mut args = allow.to_vec();
                    args.extend(["submodule", "add", path_arg(source.path()), "link/sub"]);
                    args
                }
                "modules directory" => {
                    std::os::unix::fs::symlink(&outside, repo.join(".git/modules"))?;
                    let mut args = allow.to_vec();
                    args.extend(["submodule", "add", path_arg(source.path()), "sub"]);
                    args
                }
                _ => {
                    add_submodule(&repo, source.path(), "sub")?;
                    git(&repo, &["commit", "-q", "-m", "addsub"])?;
                    fs::remove_dir_all(repo.join("sub"))?;
                    fs::remove_dir_all(repo.join(".git/modules"))?;
                    std::os::unix::fs::symlink(&outside, repo.join("sub"))?;
                    let mut args = allow.to_vec();
                    args.extend(["submodule", "update", "--init"]);
                    args
                }
            };
            let before = snapshot(&repo)?;
            let output = run(tool, &repo, &args)?;
            outcomes.push(output.status.success());
            if tool == Tool::Rgit {
                assert!(!output.status.success(), "{case}: {}", text(&output));
                assert_eq!(snapshot(&repo)?, before, "{case}");
                assert_eq!(fs::read_dir(&outside)?.count(), 0, "{case}: wrote outside");
                assert!(!repo.join(".gitmodules").exists() || case == "submodule path");
            }
        }
        // C Git follows a symlinked `.git/modules`; it refuses the others.
        assert_eq!(outcomes[0], case == "modules directory", "{case}");
    }
    Ok(())
}

// upstream=t7424
#[test]
fn superproject_and_submodule_keep_their_own_reference_backends() -> Result {
    for (outer, inner) in [("files", "reftable"), ("reftable", "files")] {
        let source = tempfile::tempdir()?;
        init_with(source.path(), &[&format!("--ref-format={inner}")])?;
        commit_file(source.path(), "x", "1\n", "s1")?;
        commit_file(source.path(), "x", "2\n", "s2")?;
        git(source.path(), &["tag", "v1", "HEAD~1"])?;
        let (expected, actual) = twins(|root| {
            init_with(root, &[&format!("--ref-format={outer}")])?;
            commit_file(root, "top", "t\n", "base")?;
            git(
                root,
                &[
                    "-c",
                    "protocol.file.allow=always",
                    "-c",
                    &format!("init.defaultRefFormat={inner}"),
                    "submodule",
                    "add",
                    "-q",
                    path_arg(source.path()),
                    "sub",
                ],
            )?;
            git(root, &["commit", "-q", "-m", "addsub"])?;
            let sub = root.join("sub");
            git(&sub, &["config", "user.name", "Test"])?;
            git(&sub, &["config", "user.email", "test@example.invalid"])?;
            git(&sub, &["checkout", "-q", "v1"]).map(drop)
        })?;
        assert_eq!(
            git_out(
                &actual.path().join("sub"),
                &["rev-parse", "--show-ref-format"]
            )?
            .trim(),
            inner
        );
        for (dir, args) in [
            ("", &["submodule", "status"][..]),
            ("", &["status", "--porcelain=v2", "--branch"]),
            ("", &["diff", "--submodule=log"]),
            (
                "sub",
                &["rev-parse", "--show-ref-format", "HEAD", "v1", "main"],
            ),
            (
                "sub",
                &["for-each-ref", "--format=%(refname) %(objectname)"],
            ),
            ("sub", &["status", "--porcelain=v2", "--branch"]),
        ] {
            let want = run(Tool::Git, &expected.path().join(dir), args)?;
            let got = run(Tool::Rgit, &actual.path().join(dir), args)?;
            assert!(
                got.status.success(),
                "{outer}/{inner} {dir} {args:?}: {}",
                text(&got)
            );
            assert_eq!(
                stdout(&got),
                stdout(&want),
                "{outer}/{inner} {dir} {args:?}"
            );
        }
        // A commit inside the submodule lands in the submodule's own store.
        for (tool, root) in [(Tool::Git, expected.path()), (Tool::Rgit, actual.path())] {
            let sub = root.join("sub");
            write(&sub, "x", "3\n")?;
            let output = run(tool, &sub, &["commit", "-q", "-a", "-m", "s3"])?;
            assert!(output.status.success(), "{tool:?}: {}", text(&output));
        }
        assert_eq!(
            snapshot(&actual.path().join("sub"))?,
            snapshot(&expected.path().join("sub"))?
        );
        assert_eq!(snapshot(actual.path())?, snapshot(expected.path())?);
    }
    Ok(())
}

/// A repository whose `.gitmodules` blob is `contents`.
fn gitmodules_repo(root: &Path, contents: &str) -> Result {
    init(root)?;
    write(root, ".gitmodules", contents)?;
    git(root, &["add", ".gitmodules"])?;
    git(root, &["commit", "-q", "-m", "gm"]).map(drop)
}

/// Sorted, de-duplicated diagnostic lines (C Git may print one twice).
fn diagnostic_lines(output: &Output) -> Vec<String> {
    let mut lines: Vec<_> = stderr(output)
        .lines()
        .chain(stdout(output).lines())
        .map(str::to_owned)
        .collect();
    lines.sort();
    lines.dedup();
    lines
}

// upstream=t7450
#[test]
fn malformed_gitmodules_fail_fsck_and_incoming_object_checks() -> Result {
    for contents in [
        "[submodule \"../../x\"]\n\tpath = a\n\turl = https://e.invalid/x\n",
        "[submodule \"a/../b\"]\n\tpath = a\n",
        "[submodule \"..\"]\n\tpath = a\n",
        "[submodule \"\"]\n\tpath = a\n",
        "[submodule \"..a\"]\n\tpath = a\n",
        "[submodule \"s\"]\n\tpath = -bad\n\turl = https://e.invalid/x\n",
        "[submodule \"s\"]\n\tpath = a\n\turl = -upload-pack=evil\n",
        "[submodule \"s\"]\n\tpath = a\n\turl = ./%0a/x\n",
        "[submodule \"s\"]\n\tpath = a\n\turl = https://e.invalid/%0ax\n",
        "[submodule \"s\"]\n\tpath = a\n\turl = ../x\n",
        "[submodule \"s\"]\n\tpath = a\n\turl = file:///x\n",
        "[submodule \"s\"]\n\tpath = a\n\tupdate = !rm -rf\n",
        "[submodule \"s\"]\n\tpath = a\n\tupdate = rebase\n",
        "[submodule \"s\"\n broken",
    ] {
        let (expected, actual) = twins(|root| gitmodules_repo(root, contents))?;
        let want = run(Tool::Git, expected.path(), &["fsck"])?;
        let got = run(Tool::Rgit, actual.path(), &["fsck"])?;
        assert_eq!(
            got.status.code(),
            want.status.code(),
            "{contents:?}: {}",
            text(&got)
        );
        assert_eq!(
            diagnostic_lines(&got),
            diagnostic_lines(&want),
            "{contents:?}"
        );
    }
    // A case variant of the name, and a tree where a blob belongs.
    for (path, contents) in [
        (".GITMODULES", "[submodule \"../x\"]\n\tpath = a\n"),
        (".gitmodules/f", "x\n"),
    ] {
        let (expected, actual) = twins(|root| {
            init(root)?;
            write(root, path, contents)?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-q", "-m", "variant"]).map(drop)
        })?;
        let want = run(Tool::Git, expected.path(), &["fsck"])?;
        let got = run(Tool::Rgit, actual.path(), &["fsck"])?;
        assert_eq!(
            got.status.code(),
            want.status.code(),
            "{path}: {}",
            text(&got)
        );
        assert_eq!(diagnostic_lines(&got), diagnostic_lines(&want), "{path}");
    }

    // Incoming objects: both C Git and rgit reject the malicious .gitmodules
    // in quarantine before any pack or ref is published.
    let bad = tempfile::tempdir()?;
    gitmodules_repo(bad.path(), "[submodule \"../../x\"]\n\tpath = a\n")?;
    for (config, cli) in [
        (Some(("transfer.fsckObjects", "true")), None),
        (Some(("fetch.fsckObjects", "true")), None),
        (None, Some("transfer.fsckObjects=true")),
        (None, Some("fetch.fsckObjects=true")),
    ] {
        let (expected, actual) = twins(|root| {
            init(root)?;
            git(root, &["remote", "add", "origin", path_arg(bad.path())])?;
            if let Some((key, value)) = config {
                git(root, &["config", key, value])?;
            }
            Ok(())
        })?;
        let mut args = Vec::new();
        if let Some(cli) = cli {
            args.extend(["-c", cli]);
        }
        args.extend(["fetch", "origin"]);
        let (want, got) = same_outcome(expected.path(), actual.path(), &args)?;
        assert!(!want.status.success(), "{config:?} {cli:?}");
        assert!(stderr(&want).contains("gitmodulesName"), "{}", text(&want));
        assert!(stderr(&got).contains("gitmodulesName"), "{}", text(&got));
    }
    // An explicitly disabled check fetches as before.
    let (expected, actual) = twins(|root| {
        init(root)?;
        git(root, &["remote", "add", "origin", path_arg(bad.path())])?;
        git(root, &["config", "transfer.fsckObjects", "true"])?;
        git(root, &["config", "fetch.fsckObjects", "false"]).map(drop)
    })?;
    for (tool, root) in [(Tool::Git, expected.path()), (Tool::Rgit, actual.path())] {
        let output = run(tool, root, &["fetch", "origin"])?;
        assert!(output.status.success(), "{tool:?}: {}", text(&output));
        assert_eq!(
            rev(root, "refs/remotes/origin/main")?,
            rev(bad.path(), "main")?
        );
    }
    // Cloning a repo with a malicious .gitmodules and fsckObjects enabled
    // rejects before publishing the destination directory.
    let parent = tempfile::tempdir()?;
    let output = run(
        Tool::Rgit,
        parent.path(),
        &[
            "-c",
            "transfer.fsckObjects=true",
            "clone",
            path_arg(bad.path()),
            "copy",
        ],
    )?;
    assert!(!output.status.success(), "{}", text(&output));
    assert!(
        stderr(&output).contains("gitmodulesName"),
        "{}",
        text(&output)
    );
    assert!(!parent.path().join("copy").exists());
    Ok(())
}

/// Conflicting merge of `b` into `main`; `staged` changes cleanly on `b`.
fn abort_fixture(root: &Path) -> Result {
    init(root)?;
    write(root, "f", "1\n2\n3\n")?;
    write(root, "other", "u\n")?;
    write(root, "staged", "s\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-q", "-m", "base"])?;
    git(root, &["branch", "b"])?;
    commit_file(root, "f", "1\nmain\n3\n", "m")?;
    git(root, &["checkout", "-q", "b"])?;
    commit_file(root, "f", "1\nside\n3\n", "s")?;
    commit_file(root, "staged", "side2\n", "s2")?;
    git(root, &["checkout", "-q", "main"])?;
    Ok(())
}

// upstream=t7611
#[test]
fn merge_abort_keeps_unrelated_edits_and_refuses_to_lose_touched_ones() -> Result {
    // C Git starts with unrelated worktree changes; rgit requires a clean
    // start (documented) and refuses before writing.
    let (expected, actual) = twins(|root| {
        abort_fixture(root)?;
        write(root, "other", "dirty\n")
    })?;
    let want = run(Tool::Git, expected.path(), &["merge", "b"])?;
    let before = snapshot(actual.path())?;
    let got = run(Tool::Rgit, actual.path(), &["merge", "b"])?;
    assert_eq!(want.status.code(), Some(1), "{}", text(&want));
    assert!(!got.status.success(), "{}", text(&got));
    assert_eq!(snapshot(actual.path())?, before);
    assert_eq!(fs::read_to_string(actual.path().join("other"))?, "dirty\n");

    // Each tool aborts the merge it started.
    for (label, edit) in [
        ("unrelated tracked edit", Some(("other", "dirty-after\n"))),
        ("resolved conflict", Some(("f", "resolved\n"))),
        ("untracked file", Some(("new", "untracked\n"))),
        ("touched path edited", Some(("staged", "edited\n"))),
        ("no edits", None),
    ] {
        let mut outcomes = Vec::new();
        for tool in TOOLS {
            let root = tempfile::tempdir()?;
            abort_fixture(root.path())?;
            let started = run(tool, root.path(), &["merge", "b"])?;
            assert_eq!(
                started.status.code(),
                Some(1),
                "{tool:?}: {}",
                text(&started)
            );
            if let Some((path, contents)) = edit {
                write(root.path(), path, contents)?;
            }
            let output = run(tool, root.path(), &["merge", "--abort"])?;
            outcomes.push((
                output.status.success(),
                snapshot(root.path())?,
                tree_bytes(root.path())?,
                text(&output),
            ));
        }
        let (want, got) = (&outcomes[0], &outcomes[1]);
        assert_eq!(got.0, want.0, "{label}\ngit: {}\nrgit: {}", want.3, got.3);
        assert_eq!(got.1, want.1, "{label}");
        assert_eq!(got.2, want.2, "{label}");
        assert_eq!(want.0, label != "touched path edited", "{label}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Attribution and content projection (cases 81-90)
// ---------------------------------------------------------------------------

/// Four commits by three authors; the last replaces the whole file.
fn attribution_history(root: &Path) -> Result {
    init(root)?;
    write(root, "f", "a\nb\nc\n")?;
    git(root, &["add", "f"])?;
    commit_as(root, "Alice", "2026-01-01T00:00:00Z", "one")?;
    write(root, "f", "a\nB\nc\nd\n")?;
    commit_as(root, "Bob", "2026-01-02T00:00:00Z", "two")?;
    write(root, "f", "A\nB\nc\nd\ne\n")?;
    commit_as(root, "Alice", "2026-01-03T00:00:00Z", "three")?;
    write(root, "f", "Z\n")?;
    commit_as(root, "Carol", "2026-01-04T00:00:00Z", "four")
}

fn same_output(expected: &Path, actual: &Path, args: &[&str]) -> Result<Output> {
    let want = run(Tool::Git, expected, args)?;
    let got = run(Tool::Rgit, actual, args)?;
    assert_eq!(
        got.status.success(),
        want.status.success(),
        "{args:?}: {}",
        text(&got)
    );
    assert_eq!(stdout(&got), stdout(&want), "{args:?}: {}", text(&got));
    Ok(want)
}

// upstream=t8001
#[test]
fn blame_of_an_older_revision_counts_each_author_like_c_git() -> Result {
    let (expected, actual) = twins(attribution_history)?;
    for args in [
        &["blame", "--porcelain", "HEAD~1", "--", "f"][..],
        &["blame", "HEAD~2", "f"],
        &["blame", "-e", "HEAD~1", "f"],
        &["blame", "-s", "-n", "HEAD~1", "--", "f"],
    ] {
        same_output(expected.path(), actual.path(), args)?;
    }
    let porcelain = stdout(&run(
        Tool::Rgit,
        actual.path(),
        &["blame", "--line-porcelain", "HEAD~1", "--", "f"],
    )?);
    let authors = |name: &str| {
        porcelain
            .lines()
            .filter(|line| *line == format!("author {name}"))
            .count()
    };
    assert_eq!((authors("Alice"), authors("Bob")), (3, 2));
    Ok(())
}

// upstream=t8002
#[test]
fn blame_boundaries_and_unusual_requests_match_c_git() -> Result {
    let (expected, actual) = twins(attribution_history)?;
    for args in [
        &["blame", "--root", "f"][..],
        &["blame", "-b", "HEAD~1", "f"],
        &["blame", "-L", "2,3", "HEAD~1", "--", "f"],
        &["-c", "blame.showRoot=true", "blame", "HEAD~3", "--", "f"],
        &[
            "-c",
            "blame.blankBoundary=true",
            "blame",
            "HEAD~3",
            "--",
            "f",
        ],
        &["blame", "-L", "9,10", "HEAD~1", "--", "f"],
        &["blame", "HEAD", "--", "missing"],
    ] {
        same_output(expected.path(), actual.path(), args)?;
    }
    let range = "HEAD~2..HEAD~1";
    let human = same_output(expected.path(), actual.path(), &["blame", range, "--", "f"])?;
    assert!(human.status.success() && stdout(&human).lines().any(|line| line.starts_with('^')));
    let porcelain = same_output(
        expected.path(),
        actual.path(),
        &["blame", "--porcelain", range, "--", "f"],
    )?;
    assert!(
        porcelain.status.success() && stdout(&porcelain).lines().any(|line| line == "boundary")
    );
    Ok(())
}

// upstream=t8004
#[test]
fn blame_with_unmerged_index_entries_matches_c_git() -> Result {
    let (expected, actual) = twins(|root| {
        init(root)?;
        commit_file(root, "f", "1\n2\n3\n4\n5\n", "base")?;
        git(root, &["branch", "b"])?;
        commit_file(root, "f", "1\nmain\n3\n4\n5\n", "m")?;
        git(root, &["checkout", "-q", "b"])?;
        commit_file(root, "f", "1\nside\n3\n4\n5b\n", "s")?;
        git(root, &["checkout", "-q", "main"])?;
        let output = git_command(root).args(["merge", "b"]).output()?;
        assert!(!output.status.success());
        Ok(())
    })?;
    // C Git blames the conflicted file against HEAD and MERGE_HEAD.
    let want = run(Tool::Git, expected.path(), &["blame", "--porcelain", "f"])?;
    assert!(want.status.success(), "{}", text(&want));
    assert!(stdout(&want).contains(&rev(expected.path(), "b")?));
    assert!(stdout(&want).contains(&rev(expected.path(), "HEAD")?));
    assert!(stdout(&want).contains("author Not Committed Yet"));
    // Compare each line's commit without the clock-dependent synthetic date.
    let lines = same_output(expected.path(), actual.path(), &["blame", "-s", "--", "f"])?;
    assert!(lines.status.success(), "{}", text(&lines));
    // A committed revision still blames normally.
    same_output(
        expected.path(),
        actual.path(),
        &["blame", "HEAD", "--", "f"],
    )?;
    Ok(())
}

// upstream=t8006 upstream=t8007 upstream=t8010
#[test]
fn cat_file_filters_match_c_git_without_running_textconv() -> Result {
    let (expected, actual) = twins(|root| {
        init(root)?;
        write(root, ".gitattributes", "*.bin diff=up\n")?;
        git(root, &["config", "diff.up.textconv", "sed s/o/0/g"])?;
        write(root, "x.bin", "hello\nworld\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-q", "-m", "one"])?;
        write(root, "x.bin", "hello\nthere\n")?;
        git(root, &["commit", "-q", "-a", "-m", "two"]).map(drop)
    })?;
    // rgit never runs a textconv program, but blames raw bytes on request.
    same_output(
        expected.path(),
        actual.path(),
        &["blame", "--no-textconv", "x.bin"],
    )?;
    let want = run(Tool::Git, expected.path(), &["blame", "x.bin"])?;
    assert!(stdout(&want).contains("hell0"), "{}", text(&want));
    for args in [
        &["blame", "x.bin"][..],
        &["cat-file", "--textconv", "HEAD:x.bin"],
    ] {
        let got = run(Tool::Rgit, actual.path(), args)?;
        assert!(!got.status.success(), "{args:?}: {}", text(&got));
        assert!(got.stdout.is_empty(), "{args:?}");
    }
    for root in [expected.path(), actual.path()] {
        write(root, ".gitattributes", "*.bin diff=up text eol=crlf\n")?;
    }
    let filtered = same_output(
        expected.path(),
        actual.path(),
        &["cat-file", "--filters", "HEAD:x.bin"],
    )?;
    assert!(filtered.status.success(), "{}", text(&filtered));
    assert_eq!(filtered.stdout, b"hello\r\nthere\r\n");
    Ok(())
}

// upstream=t8008
#[test]
fn line_porcelain_repeats_metadata_that_porcelain_groups() -> Result {
    let (expected, actual) = twins(attribution_history)?;
    let compact = same_output(
        expected.path(),
        actual.path(),
        &["blame", "--porcelain", "HEAD~1", "--", "f"],
    )?;
    let full = same_output(
        expected.path(),
        actual.path(),
        &["blame", "--line-porcelain", "HEAD~1", "--", "f"],
    )?;
    let count = |output: &Output, prefix: &str| {
        stdout(output)
            .lines()
            .filter(|l| l.starts_with(prefix))
            .count()
    };
    assert_eq!(count(&full, "author "), 5);
    assert!(count(&compact, "author ") < 5);
    assert_eq!(count(&full, "\t"), count(&compact, "\t"));
    Ok(())
}

// upstream=t8011
#[test]
fn blame_copy_detection_attributes_split_content_to_its_source() -> Result {
    let source: String = (1..=12)
        .map(|i| format!("source line number {i} with enough alphanumeric text\n"))
        .collect();
    let lines: Vec<&str> = source.split_inclusive('\n').collect();
    let (expected, actual) = twins(|root| {
        init(root)?;
        commit_file(root, "src", &source, "src")?;
        write(root, "a", &(lines[..6].concat() + "new a\n"))?;
        write(root, "b", &lines[6..].concat())?;
        write(root, "copy", &lines[2..8].concat())?;
        git(root, &["rm", "-q", "src"])?;
        git(root, &["add", "a", "b", "copy"])?;
        git(root, &["commit", "-q", "-m", "split"]).map(drop)
    })?;
    for file in ["a", "b", "copy"] {
        for detect in [
            &[][..],
            &["-M"],
            &["-C"],
            &["-C", "-C"],
            &["-C", "-C", "-C"],
            &["-C90"],
        ] {
            for format in ["-s", "--porcelain"] {
                let mut args = vec!["blame", format];
                args.extend_from_slice(detect);
                args.push(file);
                same_output(expected.path(), actual.path(), &args)?;
            }
        }
    }
    Ok(())
}

// upstream=t8013
#[test]
fn ignored_revisions_reassign_or_mark_lines_like_c_git() -> Result {
    let (expected, actual) = twins(attribution_history)?;
    for args in [
        &["blame", "--ignore-rev", "HEAD~2", "HEAD~1", "--", "f"][..],
        &["blame", "--ignore-rev", "HEAD~1", "HEAD~1", "--", "f"],
        &[
            "-c",
            "blame.markIgnoredLines=true",
            "-c",
            "blame.markUnblamableLines=true",
            "blame",
            "--ignore-rev",
            "HEAD~2",
            "HEAD~1",
            "--",
            "f",
        ],
    ] {
        same_output(expected.path(), actual.path(), args)?;
    }
    Ok(())
}

// upstream=t8015
#[test]
fn blame_diff_algorithm_follows_option_then_configuration() -> Result {
    // Old and new contents whose Myers, patience and histogram alignments
    // attribute lines differently.
    let old = "b\na\ny\ny\nz\nb\nc\na\ny\n";
    let new = "a\ny\na\ny\nb\nx\nz\ny\nx\n";
    let (expected, actual) = twins(|root| {
        init(root)?;
        commit_file(root, "f", old, "old")?;
        commit_file(root, "f", new, "new")
    })?;
    let mut seen = std::collections::BTreeSet::new();
    for config in [None, Some("patience"), Some("histogram"), Some("minimal")] {
        for option in [
            None,
            Some("--diff-algorithm=myers"),
            Some("--diff-algorithm=patience"),
            Some("--diff-algorithm=histogram"),
            Some("--diff-algorithm=minimal"),
            Some("--minimal"),
        ] {
            let mut args = Vec::new();
            let setting = config.map(|value| format!("diff.algorithm={value}"));
            if let Some(setting) = &setting {
                args.extend(["-c", setting.as_str()]);
            }
            args.extend(["blame", "--porcelain"]);
            args.extend(option);
            args.push("f");
            let want = same_output(expected.path(), actual.path(), &args)?;
            seen.insert(stdout(&want));
        }
    }
    assert!(
        seen.len() >= 3,
        "the fixture must distinguish the algorithms"
    );
    let bogus = ["blame", "--diff-algorithm=bogus", "f"];
    assert!(!run(Tool::Rgit, actual.path(), &bogus)?.status.success());
    Ok(())
}

// ---------------------------------------------------------------------------
// Interchange and import stream integrity (cases 91-100)
// ---------------------------------------------------------------------------

/// Member names of a ZIP archive, from its central directory, and the
/// end-of-central-directory entry count (0xffff once ZIP64 is required).
fn zip_members(data: &[u8]) -> Result<(Vec<String>, u16, bool)> {
    let end = data
        .windows(4)
        .rposition(|window| window == b"PK\x05\x06")
        .ok_or("no end of central directory")?;
    let count = u16::from_le_bytes([data[end + 10], data[end + 11]]);
    let zip64 = data.windows(4).any(|window| window == b"PK\x06\x06");
    let mut names = Vec::new();
    let mut offset = 0;
    while let Some(found) = data[offset..]
        .windows(4)
        .position(|window| window == b"PK\x01\x02")
    {
        let at = offset + found;
        let name_len = usize::from(u16::from_le_bytes([data[at + 28], data[at + 29]]));
        let extra = usize::from(u16::from_le_bytes([data[at + 30], data[at + 31]]));
        let comment = usize::from(u16::from_le_bytes([data[at + 32], data[at + 33]]));
        names.push(String::from_utf8_lossy(&data[at + 46..at + 46 + name_len]).into_owned());
        offset = at + 46 + name_len + extra + comment;
    }
    Ok((names, count, zip64))
}

/// Member names of a tar archive, skipping extended headers.
fn tar_members(data: &[u8]) -> Vec<String> {
    let mut names = Vec::new();
    let mut offset = 0;
    while offset + 512 <= data.len() && data[offset] != 0 {
        let header = &data[offset..offset + 512];
        let field = |range: std::ops::Range<usize>| {
            let bytes = &header[range];
            let end = bytes
                .iter()
                .position(|&byte| byte == 0)
                .unwrap_or(bytes.len());
            String::from_utf8_lossy(&bytes[..end]).into_owned()
        };
        let size = usize::from_str_radix(field(124..136).trim(), 8).unwrap_or(0);
        if !matches!(header[156], b'g' | b'x') {
            names.push(field(345..500) + &field(0..100));
        }
        offset += 512 + size.div_ceil(512) * 512;
    }
    names
}

// upstream=t5004
#[test]
fn archives_of_an_empty_tree_and_a_zip64_tree_match_c_git() -> Result {
    let (expected, actual) = twins(|root| {
        init(root)?;
        git(root, &["commit", "-q", "--allow-empty", "-m", "empty"]).map(drop)
    })?;
    for format in ["tar", "zip"] {
        for prefix in [None, Some("--prefix=pre/")] {
            let mut args = vec!["archive", "--format", format];
            args.extend(prefix);
            args.push("HEAD");
            let want = run(Tool::Git, expected.path(), &args)?;
            let got = run(Tool::Rgit, actual.path(), &args)?;
            assert!(got.status.success(), "{args:?}: {}", text(&got));
            if format == "zip" {
                let (want_names, want_count, _) = zip_members(&want.stdout)?;
                let (got_names, got_count, _) = zip_members(&got.stdout)?;
                assert_eq!(
                    (got_names, got_count),
                    (want_names.clone(), want_count),
                    "{args:?}"
                );
                // An empty selection has no members; a prefix is a directory.
                assert_eq!(want_names.is_empty(), prefix.is_none());
            } else {
                assert_eq!(
                    tar_members(&got.stdout),
                    tar_members(&want.stdout),
                    "{args:?}"
                );
            }
        }
    }
    // More than 65,535 entries require ZIP64 records.
    let (expected, actual) = twins(|root| {
        init(root)?;
        let blob = run_input(Tool::Git, root, &["hash-object", "-w", "--stdin"], b"x\n")?;
        let blob = stdout(&blob).trim().to_owned();
        let listing: String = (0..65_540)
            .map(|i| format!("100644 blob {blob}\tf{i:05}\n"))
            .collect();
        let tree = run_input(Tool::Git, root, &["mktree"], listing.as_bytes())?;
        let tree = stdout(&tree).trim().to_owned();
        let commit = git_out(root, &["commit-tree", "-m", "z", &tree])?;
        git(root, &["update-ref", "refs/heads/main", commit.trim()])?;
        Ok(())
    })?;
    let args = ["archive", "--format=zip", "HEAD"];
    let want = run(Tool::Git, expected.path(), &args)?;
    let got = run(Tool::Rgit, actual.path(), &args)?;
    assert!(got.status.success(), "{}", stderr(&got));
    let (want_names, want_count, want_zip64) = zip_members(&want.stdout)?;
    let (got_names, got_count, got_zip64) = zip_members(&got.stdout)?;
    assert!(want_zip64 && got_zip64);
    assert_eq!((got_count, got_names.len()), (want_count, want_names.len()));
    assert_eq!(got_names, want_names);
    assert_eq!(got.stdout.len(), want.stdout.len());
    Ok(())
}

const MAIL_PATCH: &str = "diff --git a/f b/f
index 3367afd..3e75765 100644
--- a/f
+++ b/f
@@ -1 +1 @@
-old
+new =3D value
";

// upstream=t5100
#[test]
fn encoded_mail_headers_and_bodies_are_decoded_like_c_git() -> Result {
    let quoted = format!(
        "From 1111111111111111111111111111111111111111 Mon Sep 17 00:00:00 2001
From: =?UTF-8?q?J=C3=B6rg=20Tester?= <jt@example.invalid>
Date: Thu, 1 Jan 2026 00:00:00 +0000
Subject: [PATCH] =?UTF-8?q?Caf=C3=A9=20fix?= with a
 folded subject line
MIME-Version: 1.0
Content-Type: text/plain; charset=UTF-8
Content-Transfer-Encoding: quoted-printable

Body line one with =C3=A9 accent.
Second line.

---
 f | 2 +-
 1 file changed, 1 insertion(+), 1 deletion(-)

{MAIL_PATCH}--=20
2.0
"
    );
    let multipart = "From 1111111111111111111111111111111111111111 Mon Sep 17 00:00:00 2001
From: Ann Example <ann@example.invalid>
Date: Thu, 1 Jan 2026 00:00:00 +0000
Subject: [PATCH] multipart change
MIME-Version: 1.0
Content-Type: multipart/mixed; boundary=\"XYZ\"

--XYZ
Content-Type: text/plain; charset=UTF-8

Message body.
---
diff --git a/f b/f
--- a/f
+++ b/f
@@ -1 +1 @@
-old
+new
--XYZ
Content-Type: text/plain; name=\"note.txt\"
Content-Disposition: attachment; filename=\"note.txt\"

attachment text
--XYZ--
";
    for (name, mail) in [("quoted", quoted.as_str()), ("multipart", multipart)] {
        let (expected, actual) = twins(|root| {
            init(root)?;
            commit_file(root, "f", "old\n", "base")
        })?;
        let mails = tempfile::tempdir()?;
        let mbox = mails.path().join("mail.eml");
        fs::write(&mbox, mail)?;
        let before = snapshot(actual.path())?;
        let want = run(Tool::Git, expected.path(), &["am", path_arg(&mbox)])?;
        let got = run(Tool::Rgit, actual.path(), &["am", path_arg(&mbox)])?;
        assert!(want.status.success(), "{name}: {}", text(&want));
        if name == "multipart" {
            // Multipart mail is refused before anything is applied.
            assert!(!got.status.success(), "{}", text(&got));
            assert_eq!(snapshot(actual.path())?, before);
            assert_eq!(fs::read_to_string(actual.path().join("f"))?, "old\n");
            continue;
        }
        assert!(got.status.success(), "{}", text(&got));
        assert_eq!(snapshot(actual.path())?, snapshot(expected.path())?);
        let message = ["log", "-1", "--format=%an <%ae>%n%s%n%b"];
        assert_eq!(
            git_out(actual.path(), &message)?,
            git_out(expected.path(), &message)?
        );
        assert_eq!(
            fs::read_to_string(actual.path().join("f"))?,
            "new = value\n"
        );
    }
    Ok(())
}

const COMMITTER: &str = "committer T <t@example.invalid> 1767225600 +0000\n";

/// Run fast-import over `stream` with each tool on a fresh repository and
/// return both outcomes.
fn fast_import_twins(
    stream: &str,
    args: &[&str],
    setup: impl Fn(&Path) -> Result,
) -> Result<[(Output, tempfile::TempDir); 2]> {
    let mut outcomes = Vec::new();
    for tool in TOOLS {
        let root = tempfile::tempdir()?;
        init(root.path())?;
        setup(root.path())?;
        let mut command_args = vec!["fast-import"];
        command_args.extend_from_slice(args);
        let output = run_input(tool, root.path(), &command_args, stream.as_bytes())?;
        outcomes.push((output, root));
    }
    let actual = outcomes.pop().ok_or("rgit outcome")?;
    let expected = outcomes.pop().ok_or("git outcome")?;
    Ok([expected, actual])
}

fn refs_of(root: &Path) -> Result<String> {
    git_out(root, &["for-each-ref", "--format=%(refname) %(objectname)"])
}

// upstream=t9300
#[test]
fn fast_import_publishes_only_accepted_states() -> Result {
    let c = COMMITTER;
    let first = format!(
        "commit refs/heads/main\nmark :1\n{c}data 2\nm1\nM 100644 inline f\ndata 2\nhi\n\n"
    );
    for (name, stream) in [
        (
            "undefined mark",
            format!("{first}commit refs/heads/side\n{c}data 2\nm2\nfrom :99\n\n"),
        ),
        ("unknown command", format!("{first}bogus command\n")),
        ("short data", "blob\nmark :1\ndata 5\nhi\n".to_owned()),
        (
            "bad mode after a checkpoint",
            format!(
                "{first}checkpoint\n\ncommit refs/heads/main\n{c}data 2\nm3\nfrom :1\nM 999999 inline h\ndata 2\nyo\n\n"
            ),
        ),
        ("feature after data", format!("{first}feature done\n")),
        (
            "missing parent",
            format!(
                "{first}commit refs/heads/main\n{c}data 2\nm2\nfrom 1234567890123456789012345678901234567890\n\n"
            ),
        ),
        ("done", format!("{first}done\n")),
        // A null `from` deletes a reset branch or starts a root commit.
        (
            "reset to null",
            format!(
                "{first}reset refs/heads/gone\nfrom :1\n\nreset refs/heads/gone\nfrom 0000000000000000000000000000000000000000\n\n"
            ),
        ),
        (
            "commit from null",
            format!(
                "{first}commit refs/heads/main\n{c}data 2\nm2\nfrom 0000000000000000000000000000000000000000\nM 100644 inline g\ndata 2\nyo\n\n"
            ),
        ),
    ] {
        let [(want, expected), (got, actual)] =
            fast_import_twins(&stream, &["--quiet"], |_| Ok(()))?;
        assert_eq!(
            got.status.success(),
            want.status.success(),
            "{name}: {}",
            text(&got)
        );
        assert_eq!(refs_of(actual.path())?, refs_of(expected.path())?, "{name}");
    }
    Ok(())
}

// upstream=t9301
#[test]
fn fast_import_note_records_match_c_git() -> Result {
    let c = COMMITTER;
    let stream = format!(
        "commit refs/heads/main\nmark :1\n{c}data 2\nm1\nM 100644 inline f\ndata 2\nhi\n\n\
         commit refs/notes/commits\n{c}data 2\nn1\nN inline :1\ndata 5\nnote\n\n"
    );
    let [(want, expected), (got, actual)] = fast_import_twins(&stream, &["--quiet"], |_| Ok(()))?;
    assert!(want.status.success(), "{}", text(&want));
    assert!(got.status.success(), "{}", text(&got));
    let show = &["notes", "show", "main"];
    let note = git_out(expected.path(), show)?;
    assert_eq!(note, "note\n");
    assert_eq!(git_out(actual.path(), show)?, note);
    assert_eq!(refs_of(actual.path())?, refs_of(expected.path())?);
    Ok(())
}

// upstream=t9302 upstream=t9303
#[test]
fn fast_import_storage_settings_keep_objects_readable_and_reachable() -> Result {
    let c = COMMITTER;
    let stream = format!(
        "blob\nmark :1\ndata 2\nhi\nblob\nmark :2\ndata 3\nyo\n\n\
         commit refs/heads/main\nmark :3\n{c}data 2\nm1\nM 100644 :1 f\nM 100644 :2 g\n\n"
    );
    for setting in [
        None,
        Some(("fastimport.unpackLimit", "100")),
        Some(("fastimport.unpackLimit", "2")),
        Some(("transfer.unpackLimit", "100")),
        Some(("pack.compression", "0")),
        Some(("core.compression", "9")),
    ] {
        let [(want, expected), (got, actual)] = fast_import_twins(&stream, &["--quiet"], |root| {
            if let Some((key, value)) = setting {
                git(root, &["config", key, value])?;
            }
            Ok(())
        })?;
        assert!(
            want.status.success() && got.status.success(),
            "{setting:?}: {}",
            text(&got)
        );
        assert_eq!(refs_of(actual.path())?, refs_of(expected.path())?);
        let fsck = git_command(actual.path())
            .args(["fsck", "--full", "--strict"])
            .output()?;
        assert!(fsck.status.success(), "{}", text(&fsck));
        for path in ["main:f", "main:g"] {
            assert_eq!(
                git_out(actual.path(), &["cat-file", "-p", path])?,
                git_out(expected.path(), &["cat-file", "-p", path])?
            );
        }
        // C Git unpacks an import below its unpack limit (100 by default);
        // rgit always keeps the pack (documented).
        let packs = |root: &Path| -> Result<usize> {
            Ok(fs::read_dir(root.join(".git/objects/pack"))?
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".pack"))
                .count())
        };
        assert_eq!(packs(actual.path())?, 1, "{setting:?}");
        let unpacked =
            setting.is_none_or(|(key, value)| !(key == "fastimport.unpackLimit" && value == "2"));
        assert_eq!(
            packs(expected.path())?,
            usize::from(!unpacked),
            "{setting:?}"
        );
    }
    Ok(())
}

// upstream=t9304
#[test]
fn fast_import_marks_round_trip_and_malformed_marks_are_refused() -> Result {
    let c = COMMITTER;
    let first = format!(
        "blob\nmark :1\ndata 2\nhi\ncommit refs/heads/main\nmark :2\n{c}data 2\nm1\nM 100644 :1 f\n\n"
    );
    let second =
        format!("commit refs/heads/main\nmark :3\n{c}data 2\nm2\nfrom :2\nM 100644 :1 g\n\n");
    let mut results = Vec::new();
    for tool in TOOLS {
        let root = tempfile::tempdir()?;
        init(root.path())?;
        let marks1 = root.path().join("m1");
        let marks2 = root.path().join("m2");
        let export = format!("--export-marks={}", path_arg(&marks1));
        let output = run_input(
            tool,
            root.path(),
            &["fast-import", "--quiet", &export],
            first.as_bytes(),
        )?;
        assert!(output.status.success(), "{tool:?}: {}", text(&output));
        let import = format!("--import-marks={}", path_arg(&marks1));
        let export = format!("--export-marks={}", path_arg(&marks2));
        let output = run_input(
            tool,
            root.path(),
            &["fast-import", "--quiet", &import, &export],
            second.as_bytes(),
        )?;
        assert!(output.status.success(), "{tool:?}: {}", text(&output));
        let sorted = |path: &Path| -> Result<Vec<String>> {
            let mut lines: Vec<_> = fs::read_to_string(path)?
                .lines()
                .map(str::to_owned)
                .collect();
            lines.sort();
            Ok(lines)
        };
        results.push((
            sorted(&marks1)?,
            sorted(&marks2)?,
            rev(root.path(), "main")?,
        ));
    }
    assert_eq!(results[1], results[0]);
    for bad in [
        "garbage\n".to_owned(),
        ":1 zzzz\n".to_owned(),
        format!(":x {}\n", "0".repeat(40)),
        format!(":2 {}\n", "1234567890".repeat(4)),
    ] {
        for tool in TOOLS {
            let root = tempfile::tempdir()?;
            init(root.path())?;
            let marks = root.path().join("bad");
            fs::write(&marks, &bad)?;
            let import = format!("--import-marks={}", path_arg(&marks));
            let output = run_input(
                tool,
                root.path(),
                &["fast-import", "--quiet", &import],
                second.as_bytes(),
            )?;
            assert!(
                !output.status.success(),
                "{tool:?} {bad:?}: {}",
                text(&output)
            );
            assert_eq!(refs_of(root.path())?, "", "{tool:?} {bad:?}");
        }
    }
    Ok(())
}

fn signed_stream(signatures: &[&str], encoding: bool) -> String {
    let signature =
        "-----BEGIN PGP SIGNATURE-----\n\niQEzBAABCAAdFiEE\n-----END PGP SIGNATURE-----\n";
    let mut stream = format!("commit refs/heads/main\n{COMMITTER}");
    for header in signatures {
        stream += &format!("gpgsig {header}\ndata {}\n{signature}", signature.len());
    }
    if encoding {
        stream += "encoding ISO-8859-1\n";
    }
    stream + "data 2\nm1\nM 100644 inline f\ndata 2\nhi\n\n"
}

// upstream=t9305
#[test]
fn fast_import_signed_commit_modes_match_c_git() -> Result {
    for (signatures, encoding) in [
        (&["sha1 openpgp"][..], false),
        (&["sha1 openpgp"], true),
        (&["sha256 openpgp", "sha1 x509"], false),
        (&["sha1 openpgp", "sha1 openpgp"], false),
        (&["sha1"], false),
        (&["md5 openpgp"], false),
    ] {
        let stream = signed_stream(signatures, encoding);
        for mode in [
            None,
            Some("verbatim"),
            Some("warn-verbatim"),
            Some("strip"),
            Some("warn-strip"),
            Some("abort"),
        ] {
            let option = mode.map(|mode| format!("--signed-commits={mode}"));
            let mut args = vec!["--quiet"];
            args.extend(option.as_deref());
            let [(want, expected), (got, actual)] = fast_import_twins(&stream, &args, |_| Ok(()))?;
            let label = format!("{signatures:?} encoding={encoding} {mode:?}");
            assert_eq!(
                got.status.success(),
                want.status.success(),
                "{label}: {}",
                text(&got)
            );
            assert_eq!(
                refs_of(actual.path())?,
                refs_of(expected.path())?,
                "{label}"
            );
            if want.status.success() {
                let warnings = |output: &Output| -> Vec<String> {
                    stderr(output)
                        .lines()
                        .filter(|line| line.starts_with("warning:"))
                        .map(str::to_owned)
                        .collect()
                };
                assert_eq!(warnings(&got), warnings(&want), "{label}");
            }
        }
    }
    Ok(())
}

// upstream=t9350
#[test]
fn exported_histories_reimport_to_the_same_refs_across_tools() -> Result {
    let source = tempfile::tempdir()?;
    init(source.path())?;
    commit_file(source.path(), "a", "1", "one")?;
    git(source.path(), &["tag", "-a", "-m", "ann", "v1"])?;
    commit_file(source.path(), "sp ace/b", "2", "two")?;
    git(source.path(), &["checkout", "-q", "-b", "side"])?;
    commit_file(source.path(), "c", "3", "three")?;
    git(source.path(), &["checkout", "-q", "main"])?;
    git(
        source.path(),
        &["merge", "-q", "--no-ff", "-m", "merge", "side"],
    )?;
    git(source.path(), &["tag", "light"])?;
    git(source.path(), &["branch", "old", "main~1"])?;
    for selection in [
        &["--all"][..],
        &["main"],
        &["main", "^old"],
        &["--branches"],
        &["--tags"],
        &["side", "v1"],
    ] {
        let mut results = BTreeMap::new();
        for exporter in TOOLS {
            for importer in TOOLS {
                let root = tempfile::tempdir()?;
                let marks = root.path().join("marks");
                let mut args = vec![
                    "fast-export".to_owned(),
                    format!("--export-marks={}", path_arg(&marks)),
                ];
                args.extend(selection.iter().map(|arg| (*arg).to_owned()));
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                let stream = run(exporter, source.path(), &args)?;
                assert!(
                    stream.status.success(),
                    "{exporter:?} {selection:?}: {}",
                    text(&stream)
                );
                let destination = root.path().join("dest");
                init(&destination)?;
                let output = run_input(
                    importer,
                    &destination,
                    &["fast-import", "--quiet"],
                    &stream.stdout,
                )?;
                assert!(output.status.success(), "{importer:?}: {}", text(&output));
                // Every exported commit is in the marks file.
                let marked: Vec<String> = fs::read_to_string(&marks)?
                    .lines()
                    .filter_map(|line| line.split(' ').nth(1).map(str::to_owned))
                    .collect();
                for id in &marked {
                    let kind = git_out(source.path(), &["cat-file", "-t", id])?;
                    assert!(matches!(kind.trim(), "commit" | "tag"), "{kind}");
                }
                results.insert(
                    (exporter == Tool::Rgit, importer == Tool::Rgit),
                    refs_of(&destination)?,
                );
            }
        }
        let first = results.values().next().cloned().unwrap_or_default();
        assert!(
            results.values().all(|refs| *refs == first),
            "{selection:?}: {results:?}"
        );
    }
    Ok(())
}

// upstream=t9351
#[test]
fn anonymized_exports_reimport_like_c_git() -> Result {
    let repo = tempfile::tempdir()?;
    init(repo.path())?;
    commit_file(repo.path(), "secret-name", "secret", "secret subject")?;
    // Compare the history Git reconstructs, allowing different stream framing.
    let reimport = |exporter| -> Result<String> {
        let stream = run(
            exporter,
            repo.path(),
            &["fast-export", "--anonymize", "--all"],
        )?;
        assert!(stream.status.success(), "{exporter:?}: {}", text(&stream));
        assert!(!stdout(&stream).contains("secret"), "{exporter:?}");
        let dest = tempfile::tempdir()?;
        init(dest.path())?;
        let imported = run_input(
            Tool::Git,
            dest.path(),
            &["fast-import", "--quiet"],
            &stream.stdout,
        )?;
        assert!(imported.status.success(), "{}", text(&imported));
        assert_eq!(
            git_out(dest.path(), &["rev-list", "--all", "--count"])?,
            "1\n"
        );
        refs_of(dest.path())
    };
    assert_eq!(reimport(Tool::Rgit)?, reimport(Tool::Git)?);
    Ok(())
}
