//! PWR-553: bisect `--no-checkout`, `--first-parent`, pathspecs and
//! `replay`; `combine:` and `sparse:oid` object filters; `branch -v` with
//! ancestry and sort filters; and `format-patch --base=auto`. Every case is
//! compared with black-box C Git across SHA-1/SHA-256 and files/reftable.

#[allow(unused_imports)]
use crate::support;

use std::{
    collections::BTreeSet,
    fs,
    path::Path,
    process::{Command, Output},
};
use support::{Result, git, git_command, rgit};

const MATRIX: [(&str, &str); 4] = [
    ("sha1", "files"),
    ("sha1", "reftable"),
    ("sha256", "files"),
    ("sha256", "reftable"),
];

fn init(root: &Path, hash: &str, refs: &str) -> Result<bool> {
    let mut args = vec!["init", "-q", "-b", "main", "--object-format", hash];
    if refs == "reftable" {
        args.push("--ref-format=reftable");
    }
    let output = git_command(root).args(&args).output()?;
    if output.status.success() {
        return Ok(true);
    }
    if refs == "reftable"
        && std::env::var_os("CI").is_none()
        && String::from_utf8_lossy(&output.stderr).contains("unknown option")
    {
        eprintln!("SKIP {hash}/{refs}: C Git lacks reftable fixtures");
        return Ok(false);
    }
    Err(format!("git {args:?}: {output:?}").into())
}

fn run_git(root: &Path, args: &[&str]) -> Result<Output> {
    Ok(git_command(root).args(args).output()?)
}

fn run_rgit(root: &Path, args: &[&str]) -> Result<Output> {
    rgit(root, args)
}

type Tool = fn(&Path, &[&str]) -> Result<Output>;

fn rev(root: &Path, name: &str) -> Result<String> {
    Ok(String::from_utf8(git(root, &["rev-parse", name])?.stdout)?
        .trim_end()
        .to_owned())
}

fn optional_rev(root: &Path, name: &str) -> Result<Option<String>> {
    let output = run_git(root, &["rev-parse", "-q", "--verify", name])?;
    Ok(output.status.success().then(|| {
        String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_owned()
    }))
}

fn write(root: &Path, path: &str, data: &str) -> Result {
    let path = root.join(path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, data)?;
    Ok(())
}

fn commit(root: &Path, subject: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-q", "-m", subject])?;
    Ok(())
}

// --- bisect -------------------------------------------------------------

/// A history with a merged side branch whose commits touch `src/` and `doc`
/// unevenly. The `bug` file appears in `c4`, which also changes `src/a`.
fn bisect_history(root: &Path) -> Result<String> {
    write(root, "README", "base\n")?;
    write(root, "src/a", "0\n")?;
    commit(root, "c0")?;
    let base = rev(root, "HEAD")?;
    write(root, "doc", "1\n")?;
    commit(root, "c1")?;
    write(root, "src/a", "1\n")?;
    commit(root, "c2")?;
    git(root, &["checkout", "-q", "-b", "side"])?;
    write(root, "src/b", "1\n")?;
    commit(root, "s1")?;
    write(root, "doc", "2\n")?;
    commit(root, "s2")?;
    write(root, "src/b", "2\n")?;
    commit(root, "s3")?;
    git(root, &["checkout", "-q", "main"])?;
    write(root, "other", "1\n")?;
    commit(root, "c3")?;
    write(root, "src/a", "2\n")?;
    write(root, "bug", "1\n")?;
    commit(root, "c4")?;
    git(root, &["merge", "-q", "--no-ff", "-m", "m1", "side"])?;
    write(root, "doc", "3\n")?;
    commit(root, "c5")?;
    write(root, "src/a", "3\n")?;
    commit(root, "c6")?;
    write(root, "other", "2\n")?;
    commit(root, "c7")?;
    Ok(base)
}

#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    files: Vec<(&'static str, Option<Vec<u8>>)>,
    bisect_head: Option<String>,
    expected: Option<String>,
    head: String,
    symbolic: Vec<u8>,
    refs: Vec<u8>,
}

fn snapshot(root: &Path) -> Result<Snapshot> {
    let mut files = Vec::new();
    for name in [
        "BISECT_START",
        "BISECT_NAMES",
        "BISECT_TERMS",
        "BISECT_FIRST_PARENT",
        "BISECT_LOG",
        "BISECT_ANCESTORS_OK",
    ] {
        files.push((name, fs::read(root.join(".git").join(name)).ok()));
    }
    Ok(Snapshot {
        files,
        bisect_head: optional_rev(root, "BISECT_HEAD")?,
        expected: optional_rev(root, "BISECT_EXPECTED_REV")?,
        head: rev(root, "HEAD")?,
        symbolic: run_git(root, &["symbolic-ref", "-q", "HEAD"])?.stdout,
        refs: git(root, &["for-each-ref", "refs/bisect"])?.stdout,
    })
}

fn is_bad(root: &Path, id: &str) -> Result<bool> {
    Ok(run_git(root, &["cat-file", "-e", &format!("{id}:bug")])?
        .status
        .success())
}

struct Session<'a> {
    start: &'a [&'a str],
    old: &'a str,
    new: &'a str,
}

/// Drive a session to its end, marking the current candidate (no explicit
/// revision) by whether it contains the bug. Returns the tested candidates,
/// the final exit code and the state before reset.
fn drive(
    root: &Path,
    start: Tool,
    mark: Tool,
    session: &Session<'_>,
) -> Result<(Vec<String>, Option<i32>, Snapshot)> {
    let mut args = vec!["bisect", "start"];
    args.extend(session.start);
    let output = start(root, &args)?;
    let mut code = output.status.code();
    assert!(matches!(code, Some(0 | 4)), "{args:?}: {output:?}");
    let mut tested = Vec::new();
    for _ in 0..32 {
        let log = fs::read(root.join(".git/BISECT_LOG")).unwrap_or_default();
        if code == Some(4) || log.windows(9).any(|window| window == b"# first '") {
            break;
        }
        let Some(candidate) = optional_rev(root, "BISECT_EXPECTED_REV")? else {
            break;
        };
        let word = if is_bad(root, &candidate)? {
            session.new
        } else {
            session.old
        };
        tested.push(candidate);
        let output = mark(root, &["bisect", word])?;
        code = output.status.code();
        assert!(matches!(code, Some(0 | 4)), "{word}: {output:?}");
    }
    Ok((tested, code, snapshot(root)?))
}

fn reset(root: &Path, tool: Tool) -> Result {
    let output = tool(root, &["bisect", "reset"])?;
    assert!(output.status.success(), "{output:?}");
    assert!(!root.join(".git/BISECT_START").exists());
    assert!(!root.join(".git/BISECT_HEAD").exists());
    assert!(!root.join(".git/BISECT_FIRST_PARENT").exists());
    assert!(optional_rev(root, "BISECT_HEAD")?.is_none());
    Ok(())
}

#[test]
fn bisect_modes_and_pathspecs_match_c_git_across_formats() -> Result {
    for (hash, refs) in MATRIX {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        if !init(root, hash, refs)? {
            continue;
        }
        let base = bisect_history(root)?;
        let tip = rev(root, "HEAD")?;
        let sessions: Vec<Vec<&str>> = vec![
            vec!["--no-checkout", "HEAD", &base],
            vec!["--first-parent", "HEAD", &base],
            vec!["HEAD", &base, "--", "src"],
            vec![
                "--no-checkout",
                "HEAD",
                "--first-parent",
                &base,
                "--",
                "src",
                "doc",
            ],
            vec!["--no-checkout", "HEAD", &base, "--", "doc"],
            vec!["HEAD", "HEAD~1", "--", "src"],
        ];
        for start in &sessions {
            let session = Session {
                start,
                old: "good",
                new: "bad",
            };
            let oracle = drive(root, run_git, run_git, &session)?;
            reset(root, run_git)?;
            let mut pairs: Vec<(Tool, Tool, &str)> = vec![(run_rgit, run_rgit, "rgit")];
            if start.contains(&"--no-checkout") {
                pairs.push((run_rgit, run_git, "rgit start, git marks"));
                pairs.push((run_git, run_rgit, "git start, rgit marks"));
            }
            for (first, then, label) in pairs {
                let actual = drive(root, first, then, &session)?;
                assert_eq!(actual, oracle, "{hash}/{refs} {start:?} {label}");
                reset(root, then)?;
                assert_eq!(rev(root, "HEAD")?, tip);
                assert_eq!(
                    run_git(root, &["symbolic-ref", "HEAD"])?.stdout,
                    b"refs/heads/main\n"
                );
            }
        }
        let custom = ["--term-old=fast", "--term-new=slow", "--no-checkout"];
        let mut start = custom.to_vec();
        start.extend(["HEAD", &base, "--", "src", "it's here"]);
        let session = Session {
            start: &start,
            old: "fast",
            new: "slow",
        };
        let oracle = drive(root, run_git, run_git, &session)?;
        reset(root, run_git)?;
        let actual = drive(root, run_rgit, run_rgit, &session)?;
        assert_eq!(actual, oracle, "{hash}/{refs} custom terms");
        reset(root, run_rgit)?;
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn bisect_no_checkout_tolerates_dirty_worktrees_and_marks_bisect_head() -> Result {
    for (hash, refs) in MATRIX {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        if !init(root, hash, refs)? {
            continue;
        }
        let base = bisect_history(root)?;
        write(root, "src/a", "dirty\n")?;
        write(root, "untracked", "x\n")?;
        let index = fs::read(root.join(".git/index"))?;
        // A checkout session refuses the dirty worktree before writing.
        let refused = rgit(root, &["bisect", "start", "HEAD", &base])?;
        assert_eq!(refused.status.code(), Some(128), "{refused:?}");
        assert!(!root.join(".git/BISECT_START").exists());
        let started = rgit(root, &["bisect", "start", "--no-checkout", "HEAD", &base])?;
        assert!(started.status.success(), "{started:?}");
        let candidate = optional_rev(root, "BISECT_HEAD")?.ok_or("missing BISECT_HEAD")?;
        assert_eq!(
            optional_rev(root, "BISECT_EXPECTED_REV")?,
            Some(candidate.clone())
        );
        assert_eq!(fs::read_to_string(root.join("src/a"))?, "dirty\n");
        // `bisect good` without a revision marks BISECT_HEAD, not HEAD.
        assert!(rgit(root, &["bisect", "good"])?.status.success());
        assert_eq!(
            rev(root, &format!("refs/bisect/good-{candidate}"))?,
            candidate
        );
        // `bisect run` tests the no-checkout candidate in place.
        let run = Command::new(env!("CARGO_BIN_EXE_rgit"))
            .arg("-C")
            .arg(root)
            .args(["bisect", "run"])
            .arg(std::env::current_exe()?)
            .args([
                "--exact",
                "bisect_filters_branch_base::no_checkout_run_probe",
                "--quiet",
            ])
            .env("RGIT_TEST_PWR553_PROBE", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
            .output()?;
        assert!(run.status.success(), "{run:?}");
        assert!(
            String::from_utf8_lossy(&run.stdout).contains("is the first 'bad' commit"),
            "{run:?}"
        );
        assert_eq!(rev(root, "refs/bisect/bad")?, rev(root, ":/c4")?);
        assert_eq!(fs::read_to_string(root.join("src/a"))?, "dirty\n");
        assert_eq!(
            run_git(root, &["symbolic-ref", "HEAD"])?.stdout,
            b"refs/heads/main\n"
        );
        assert!(rgit(root, &["bisect", "reset"])?.status.success());
        assert!(optional_rev(root, "BISECT_HEAD")?.is_none());
        assert_eq!(fs::read_to_string(root.join("src/a"))?, "dirty\n");
        // A no-checkout session never rewrites the index.
        assert_eq!(fs::read(root.join(".git/index"))?, index);
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

/// Seeded model-based differential check: random merge DAGs with distinct
/// commit dates, bisected to a random first-bad commit by C Git and rgit,
/// must test the same candidates in the same order.
#[test]
fn bisect_candidates_match_c_git_on_seeded_merge_dags() -> Result {
    let mut checked = 0;
    for (index, (hash, refs)) in MATRIX.into_iter().enumerate() {
        let seeds = if index == 0 {
            0..24u64
        } else {
            100 * index as u64..100 * index as u64 + 6
        };
        for seed in seeds {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            if !init(root, hash, refs)? {
                continue;
            }
            let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
            let mut next = |bound: usize| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state % bound as u64) as usize
            };
            let tree = String::from_utf8(git(root, &["write-tree"])?.stdout)?
                .trim_end()
                .to_owned();
            let commit = |parents: &[&String], subject: &str, time: usize| -> Result<String> {
                let date = format!("{} +0000", 1_700_000_000 + time * 60);
                let mut command = git_command(root);
                command
                    .env("GIT_AUTHOR_DATE", &date)
                    .env("GIT_COMMITTER_DATE", &date)
                    .args(["commit-tree", &tree, "-m", subject]);
                for parent in parents {
                    command.args(["-p", parent]);
                }
                let output = command.output()?;
                assert!(output.status.success(), "{output:?}");
                Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
            };
            let count = 6 + next(9);
            let mut ids = vec![commit(&[], "root", 0)?];
            for node in 1..count {
                let mut parents = vec![node.saturating_sub(4) + next(node.min(4))];
                if node > 2 && next(100) < 35 {
                    let other = next(node);
                    if !parents.contains(&other) {
                        parents.push(other);
                    }
                }
                let parents: Vec<_> = parents.iter().map(|&parent| &ids[parent]).collect();
                let id = commit(&parents, &format!("n{node}"), node)?;
                ids.push(id);
            }
            let tip = ids[count - 1].clone();
            git(root, &["reset", "-q", "--hard", &tip])?;
            let trigger = ids[1 + next(count - 1)].clone();
            let mut sequences = Vec::new();
            for tool in [run_git as Tool, run_rgit] {
                let mut tested = Vec::new();
                let started = tool(root, &["bisect", "start", &tip, &ids[0]])?;
                assert!(started.status.success(), "{started:?}");
                for _ in 0..20 {
                    let log = fs::read(root.join(".git/BISECT_LOG"))?;
                    if log.windows(9).any(|window| window == b"# first '") {
                        break;
                    }
                    let head = rev(root, "HEAD")?;
                    let bad = run_git(root, &["merge-base", "--is-ancestor", &trigger, &head])?
                        .status
                        .success();
                    tested.push(head);
                    let marked = tool(root, &["bisect", if bad { "bad" } else { "good" }])?;
                    assert!(marked.status.success(), "{marked:?}");
                }
                sequences.push((tested, rev(root, "refs/bisect/bad")?));
                reset(root, tool)?;
            }
            assert_eq!(sequences[0], sequences[1], "{hash}/{refs} seed {seed}");
            checked += 1;
        }
    }
    assert!(checked >= 24);
    Ok(())
}

/// The `bisect run` program: this test binary re-entered in the worktree.
/// It fails when the no-checkout candidate contains the bug.
#[test]
fn no_checkout_run_probe() -> Result {
    if std::env::var_os("RGIT_TEST_PWR553_PROBE").is_none() {
        return Ok(());
    }
    let here = std::env::current_dir()?;
    let bad = run_git(&here, &["cat-file", "-e", "BISECT_HEAD:bug"])?
        .status
        .success();
    std::process::exit(i32::from(bad))
}

#[test]
fn bisect_replay_matches_c_git_and_refuses_malformed_scripts_before_writing() -> Result {
    for (hash, refs) in MATRIX {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        if !init(root, hash, refs)? {
            continue;
        }
        let base = bisect_history(root)?;
        for start in [
            vec![
                "--no-checkout",
                "--first-parent",
                "HEAD",
                &base,
                "--",
                "src",
            ],
            vec!["HEAD", &base, "--", "src", "doc"],
            vec!["--term-new=slow", "HEAD", "--term-old=fast", &base],
        ] {
            let (old, new) = if start[0].starts_with("--term") {
                ("fast", "slow")
            } else {
                ("good", "bad")
            };
            let session = Session {
                start: &start,
                old,
                new,
            };
            drive(root, run_git, run_git, &session)?;
            let log = git(root, &["bisect", "log"])?.stdout;
            let script = root.join(".git/saved-log");
            fs::write(&script, &log)?;
            reset(root, run_git)?;
            let replayed = run_git(root, &["bisect", "replay", ".git/saved-log"])?;
            assert!(replayed.status.success(), "{replayed:?}");
            let oracle = snapshot(root)?;
            reset(root, run_git)?;
            let ours = rgit(root, &["bisect", "replay", ".git/saved-log"])?;
            assert!(ours.status.success(), "{ours:?}");
            assert_eq!(snapshot(root)?, oracle, "{hash}/{refs} {start:?}");
            assert_eq!(rgit(root, &["bisect", "log"])?.stdout, log);
            reset(root, run_rgit)?;
        }
        let tip = rev(root, "HEAD")?;
        let malformed = [
            "git bisect frob HEAD\n".to_owned(),
            "git bisect good HEAD\n".to_owned(),
            format!("git bisect start 'HEAD' '{base}'\ngit bisect frob {tip}\n"),
            format!("git bisect start 'HEAD' '{base}'\ngit bisect good\n"),
            format!("git bisect start 'HEAD' '{base}\n"),
            format!("git bisect start HEAD $(touch pwned) {base}\n"),
            format!("git bisect start 'HEAD' '{base}'\ngit bisect good no-such-rev\n"),
            format!("git bisect start 'HEAD' '{base}'\ngit bisect start 'HEAD'\n"),
            format!("git bisect start '--bogus' 'HEAD' '{base}'\n"),
            format!("rm -rf /\ngit bisect start 'HEAD' '{base}'\n"),
        ];
        for script in &malformed {
            fs::write(root.join(".git/bad-log"), script)?;
            let refused = rgit(root, &["bisect", "replay", ".git/bad-log"])?;
            assert_eq!(refused.status.code(), Some(128), "{script}: {refused:?}");
            assert!(!root.join(".git/BISECT_START").exists(), "{script}");
            assert!(!root.join(".git/BISECT_LOG").exists(), "{script}");
            assert!(!root.join("pwned").exists());
            assert_eq!(git(root, &["for-each-ref", "refs/bisect"])?.stdout, b"");
            assert_eq!(rev(root, "HEAD")?, tip);
        }
        // An active session is never replaced by a replay.
        git(root, &["bisect", "start", "--no-checkout", "HEAD", &base])?;
        let before = snapshot(root)?;
        fs::write(
            root.join(".git/bad-log"),
            format!("git bisect start 'HEAD' '{base}'\n"),
        )?;
        let refused = rgit(root, &["bisect", "replay", ".git/bad-log"])?;
        assert_eq!(refused.status.code(), Some(128), "{refused:?}");
        assert_eq!(snapshot(root)?, before);
        reset(root, run_rgit)?;
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn bisect_no_checkout_and_path_sessions_recover_each_persisted_transition() -> Result {
    for (hash, refs) in MATRIX {
        for (start, cuts) in [
            (
                &[
                    "--no-checkout",
                    "--first-parent",
                    "HEAD",
                    "HEAD~7",
                    "--",
                    "src",
                ][..],
                &[
                    "bisect.before-journal",
                    "bisect.after-journal",
                    "bisect.after-head",
                    "bisect.after-state-file",
                    "bisect.before-journal-removal",
                ][..],
            ),
            (
                &["HEAD", "HEAD~7", "--", "src"],
                &[
                    "bisect.after-journal",
                    "bisect.after-worktree",
                    "bisect.after-index",
                    "bisect.after-head",
                    "bisect.after-state-file",
                    "bisect.before-journal-removal",
                ],
            ),
        ] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            if !init(root, hash, refs)? {
                continue;
            }
            bisect_history(root)?;
            let mut args = vec!["bisect", "start"];
            args.extend(start);
            git(root, &args)?;
            let oracle = snapshot(root)?;
            git(root, &["bisect", "reset"])?;
            for cut in cuts {
                let failed = Command::new(env!("CARGO_BIN_EXE_rgit"))
                    .arg("-C")
                    .arg(root)
                    .args(&args)
                    .env("RGIT_FAILPOINT", format!("{cut}:error"))
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
                    .output()?;
                assert_eq!(failed.status.code(), Some(128), "{cut}: {failed:?}");
                if *cut == "bisect.before-journal" {
                    // Nothing was published: no session exists.
                    assert!(!root.join(".git/BISECT_START").exists(), "{cut}");
                    assert!(!root.join(".git/rgit-bisect").exists(), "{cut}");
                    assert!(rgit(root, &args)?.status.success());
                } else {
                    assert!(root.join(".git/rgit-bisect").is_file(), "{cut}");
                    let replayed = rgit(root, &["bisect", "log"])?;
                    assert_eq!(replayed.status.code(), Some(128), "{cut}");
                    let recovered = rgit(root, &["bisect", "good"])?;
                    assert!(
                        recovered.stdout.starts_with(b"Recovered"),
                        "{hash}/{refs} {cut}: {recovered:?}"
                    );
                    assert!(!root.join(".git/rgit-bisect").exists(), "{cut}");
                }
                assert_eq!(snapshot(root)?, oracle, "{hash}/{refs} {start:?} {cut}");
                assert!(
                    git(root, &["status", "--porcelain"])?.stdout.is_empty(),
                    "{cut}"
                );
                reset(root, run_git)?;
                git(root, &["fsck", "--strict"])?;
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_live_and_final_unmap_bisect_no_checkout_and_paths() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for hash in ["sha1", "sha256"] {
        for phase in ["live", "final-unmap"] {
            for no_checkout in [true, false] {
                let fixture = tempfile::tempdir()?;
                let root = fixture.path();
                init(root, hash, "files")?;
                for i in 0..3u8 {
                    write(
                        root,
                        "mapped",
                        &String::from(char::from(b'a' + i)).repeat(4096),
                    )?;
                    commit(root, &format!("mapped {i}"))?;
                }
                let head = rev(root, "HEAD")?;
                let index = fs::read(root.join(".git/index"))?;
                let mut command = Command::new("python3");
                command
                    .arg(&helper)
                    .arg(root)
                    .arg(phase)
                    .arg("::command::")
                    .arg(env!("CARGO_BIN_EXE_rgit"))
                    .arg("-C")
                    .arg(root)
                    .args(["bisect", "start"]);
                if no_checkout {
                    command.arg("--no-checkout");
                }
                let output = command.args(["HEAD", "HEAD~2", "--", "mapped"]).output()?;
                assert!(output.status.success(), "{output:?}");
                let evidence = String::from_utf8(output.stdout)?;
                if evidence.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                    eprintln!("{evidence}");
                    continue;
                }
                assert!(evidence.contains("STATUS PASS APFS"), "{evidence}");
                let code = if no_checkout {
                    "RESULT 0 "
                } else {
                    "RESULT 128 "
                };
                assert!(
                    evidence.lines().any(|line| line.starts_with(code)),
                    "{evidence}"
                );
                assert_eq!(head, rev(root, "HEAD")?);
                assert_eq!(index, fs::read(root.join(".git/index"))?);
                assert!(!root.join(".git/rgit-bisect").exists());
                // The mapped edit survives in either case.
                let mapped = fs::read(root.join("mapped"))?;
                assert!(mapped.iter().all(|&byte| byte == (b'c' ^ 1)));
                if no_checkout {
                    assert_eq!(
                        optional_rev(root, "BISECT_HEAD")?,
                        Some(rev(root, "HEAD~1")?)
                    );
                    assert!(rgit(root, &["bisect", "reset"])?.status.success());
                } else {
                    assert!(!root.join(".git/BISECT_START").exists());
                }
                assert!(!root.join(".git/BISECT_HEAD").exists());
                eprintln!("PASS native APFS bisect no-checkout={no_checkout} {hash} {phase}");
            }
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[test]
fn native_apfs_live_and_final_unmap_bisect_no_checkout_and_paths() {
    eprintln!("SKIP bisect no-checkout live/final-unmap requires native APFS");
}

// --- object filters -----------------------------------------------------

fn filter_history(root: &Path) -> Result {
    write(root, "a/big", &"x".repeat(2000))?;
    write(root, "a/small", "s\n")?;
    write(root, "a/b/deep", "deep\n")?;
    write(root, "c/c", "c\n")?;
    write(root, "top", "top\n")?;
    write(root, "spec", "/a/\n!/a/b/\n")?;
    write(root, "spec2", "*.txt\n/c/\ndeep\n")?;
    commit(root, "one")?;
    write(root, "a/b/deep", "deeper\n")?;
    write(root, "c/notes.txt", "n\n")?;
    write(root, "a/same", "s\n")?;
    commit(root, "two")?;
    Ok(())
}

fn rev_list(tool: Tool, root: &Path, filter: &str) -> Result<Output> {
    tool(
        root,
        &[
            "rev-list",
            "--objects",
            &format!("--filter={filter}"),
            "HEAD",
        ],
    )
}

fn objects(output: &Output) -> BTreeSet<String> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn combine_and_sparse_oid_filters_match_c_git() -> Result {
    for (hash, refs) in MATRIX {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        if !init(root, hash, refs)? {
            continue;
        }
        filter_history(root)?;
        for filter in [
            "sparse:oid=HEAD:spec",
            "sparse:oid=HEAD:spec2",
            "combine:blob:limit=1k+tree:2",
            "combine:blob:none+sparse:oid=HEAD:spec",
            "combine:tree:1+blob:none",
            "combine:blob:limit=1k+sparse:oid=HEAD%3aspec",
            "combine:sparse:oid=HEAD%7e0:spec+blob:none",
            "combine:blob%3Anone+tree:3",
            "combine:combine:blob:none+tree:1",
            "combine:+blob:none",
            "combine:blob:none++tree:1",
            "combine:tree:0",
            // Refusals carry C Git's diagnostics and exit codes.
            "sparse:oid=HEAD",
            "sparse:oid=HEAD:missing",
            "sparse:oid=",
            "sparse:path=spec",
            "combine:",
            "combine:blob:none%2btree:1",
            "combine:sparse:oid=HEAD~0:spec+blob:none",
            "combine:blob%zznone",
            "combine:blob:none%",
            "combine:blob:limit=",
        ] {
            let expected = rev_list(run_git, root, filter)?;
            let actual = rev_list(run_rgit, root, filter)?;
            assert_eq!(
                (
                    actual.status.code(),
                    String::from_utf8_lossy(&actual.stdout)
                ),
                (
                    expected.status.code(),
                    String::from_utf8_lossy(&expected.stdout)
                ),
                "{hash}/{refs} {filter}"
            );
            if !expected.status.success() {
                assert_eq!(
                    String::from_utf8_lossy(&actual.stderr),
                    String::from_utf8_lossy(&expected.stderr),
                    "{hash}/{refs} {filter}"
                );
            }
        }
        // Git drops every tree when two sparse filters combine; rgit refuses.
        let refused = rev_list(
            run_rgit,
            root,
            "combine:sparse:oid=HEAD:spec+sparse:oid=HEAD:spec2",
        )?;
        assert_eq!(refused.status.code(), Some(128), "{refused:?}");
        assert!(refused.stdout.is_empty());
        // Transfers accept only blob and tree:0 filters and refuse the rest
        // before creating the destination.
        let url = format!("file://{}", root.display());
        for filter in ["combine:blob:none+tree:0", "sparse:oid=HEAD:spec"] {
            let destination = root.join(".git/clone-target");
            let refused = rgit(
                root,
                &[
                    "clone",
                    &format!("--filter={filter}"),
                    &url,
                    destination.to_str().ok_or("path")?,
                ],
            )?;
            assert_eq!(refused.status.code(), Some(128), "{filter}: {refused:?}");
            assert!(!destination.exists(), "{filter}");
        }
        // Absent and non-blob pattern objects fail closed without output.
        let tree = rev(root, "HEAD:a")?;
        let refused = rev_list(run_rgit, root, &format!("sparse:oid={tree}"))?;
        assert_eq!(refused.status.code(), Some(128));
        assert!(refused.stdout.is_empty());
    }
    Ok(())
}

/// Seeded property check: a combined filter selects exactly the intersection
/// of its parts, regardless of grouping, order or percent-encoding, and
/// matches C Git byte for byte.
#[test]
fn combined_filters_are_associative_commutative_intersections() -> Result {
    const ATOMS: [&str; 8] = [
        "blob:none",
        "blob:limit=3",
        "blob:limit=1k",
        "tree:1",
        "tree:2",
        "tree:3",
        "sparse:oid=HEAD:spec",
        "sparse:oid=HEAD:spec2",
    ];
    fn encode(spec: &str) -> String {
        let mut out = String::new();
        for byte in spec.bytes() {
            match byte {
                b'+' | b'%' | b'~' => out.push_str(&format!("%{byte:02x}")),
                _ => out.push(char::from(byte)),
            }
        }
        out
    }
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    init(root, "sha1", "files")?;
    filter_history(root)?;
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = |bound: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % bound as u64) as usize
    };
    let mut single = std::collections::HashMap::new();
    for atom in ATOMS {
        single.insert(atom, objects(&rev_list(run_rgit, root, atom)?));
    }
    for _ in 0..24 {
        let picks = [ATOMS[next(8)], ATOMS[next(8)], ATOMS[next(8)]];
        let [a, b, c] = picks;
        if picks
            .iter()
            .filter(|atom| atom.starts_with("sparse"))
            .count()
            > 1
        {
            let refused = rev_list(run_rgit, root, &format!("combine:{a}+{b}+{c}"))?;
            assert_eq!(refused.status.code(), Some(128), "{picks:?}");
            continue;
        }
        let flat = format!("combine:{a}+{b}+{c}");
        let reversed = format!("combine:{c}+{b}+{a}");
        let left = format!("combine:{}+{c}", encode(&format!("combine:{a}+{b}")));
        let right = format!("combine:{a}+{}", encode(&format!("combine:{b}+{c}")));
        let expected = &(&single[a] & &single[b]) & &single[c];
        let oracle = rev_list(run_git, root, &flat)?;
        assert!(oracle.status.success(), "{flat}: {oracle:?}");
        for spec in [&flat, &reversed, &left, &right] {
            let ours = rev_list(run_rgit, root, spec)?;
            assert!(ours.status.success(), "{spec}: {ours:?}");
            assert_eq!(objects(&ours), expected, "{spec}");
            assert_eq!(objects(&ours), objects(&oracle), "{spec}");
            assert_eq!(ours.stdout, rev_list(run_git, root, spec)?.stdout, "{spec}");
        }
    }
    Ok(())
}

// --- branch -v with filters ---------------------------------------------

fn branch_history(root: &Path) -> Result {
    write(root, "f", "A\n")?;
    commit(root, "A")?;
    write(root, "f", "B\n")?;
    commit(root, "B")?;
    git(root, &["branch", "a-very-long-feature-name", "HEAD~1"])?;
    git(root, &["branch", "Zeta"])?;
    git(root, &["checkout", "-q", "-b", "topic"])?;
    write(root, "g", "T\n")?;
    commit(root, "T with a longer subject line")?;
    git(root, &["branch", "-q", "-u", "main", "topic"])?;
    git(root, &["branch", "gone-up"])?;
    git(root, &["config", "branch.gone-up.remote", "."])?;
    git(
        root,
        &["config", "branch.gone-up.merge", "refs/heads/nothere"],
    )?;
    git(root, &["checkout", "-q", "main"])?;
    write(root, "f", "C\n")?;
    commit(root, "C")?;
    git(root, &["update-ref", "refs/remotes/origin/main", "HEAD~1"])?;
    git(
        root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    )?;
    Ok(())
}

#[test]
fn branch_verbose_with_ancestry_and_sort_filters_matches_c_git() -> Result {
    let cases: &[&[&str]] = &[
        &["branch", "-v", "--merged"],
        &["branch", "-vv", "--no-merged"],
        &["branch", "-v", "--contains", "HEAD~1"],
        &["branch", "-vv", "--no-contains", "topic"],
        &["branch", "-v", "--points-at", "HEAD~1"],
        &["branch", "-vv", "--sort=-refname"],
        &["branch", "-v", "-i", "--sort=refname"],
        &["branch", "-vv", "-a", "--sort=objectname"],
        &["branch", "-vv", "-r", "--merged"],
        &["branch", "-v", "--merged", "main", "--no-merged", "topic"],
        &["branch", "-vv", "--sort=committerdate", "-a"],
        &["branch", "-vv", "-i", "--list", "z*", "--sort=-refname"],
        &["branch", "-v"],
        &["branch", "-vv"],
        &[
            "-c",
            "color.branch=always",
            "branch",
            "-vv",
            "--sort=-refname",
            "-a",
        ],
        &["-c", "color.branch=always", "branch", "-v", "--no-merged"],
        &["-c", "color.branch=always", "branch", "-a"],
        &["-c", "color.branch=never", "branch", "-vv", "--merged"],
    ];
    for (hash, refs) in MATRIX {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        if !init(root, hash, refs)? {
            continue;
        }
        branch_history(root)?;
        for detached in [false, true] {
            if detached {
                git(root, &["checkout", "-q", "--detach", "HEAD~1"])?;
            }
            for args in cases {
                let expected = run_git(root, args)?;
                let actual = rgit(root, args)?;
                assert!(expected.status.success(), "{args:?}: {expected:?}");
                assert_eq!(
                    String::from_utf8_lossy(&actual.stdout),
                    String::from_utf8_lossy(&expected.stdout),
                    "{hash}/{refs} detached={detached} {args:?}"
                );
                assert_eq!(actual.status.code(), Some(0), "{args:?}");
            }
        }
    }
    Ok(())
}

// --- format-patch --base=auto -------------------------------------------

fn base_lines(output: &Output) -> (Option<i32>, Vec<String>) {
    let mut lines: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| {
            line.starts_with("base-commit:") || line.starts_with("prerequisite-patch-id:")
        })
        .map(str::to_owned)
        .collect();
    lines.extend(
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .map(str::to_owned),
    );
    (output.status.code(), lines)
}

#[test]
fn format_patch_auto_base_matches_c_git() -> Result {
    for (hash, refs) in MATRIX {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        if !init(root, hash, refs)? {
            continue;
        }
        git(root, &["config", "user.name", "Test"])?;
        git(root, &["config", "user.email", "test@example.invalid"])?;
        write(root, "f", "A\n")?;
        commit(root, "A")?;
        write(root, "f", "A\nB\n")?;
        commit(root, "B")?;
        git(root, &["checkout", "-q", "-b", "topic"])?;
        write(root, "g", "T1\n")?;
        commit(root, "T1")?;
        write(root, "g", "T1\nT2\n")?;
        commit(root, "T2")?;
        git(root, &["checkout", "-q", "main"])?;
        write(root, "f", "A\nB\nC\n")?;
        commit(root, "C")?;
        git(root, &["checkout", "-q", "topic"])?;
        let with = |extra: &[&'static str]| -> Vec<&'static str> {
            let mut args: Vec<&'static str> = vec!["format-patch", "--stdout"];
            args.extend(extra);
            args
        };
        let compare = |args: &[&str], label: &str| -> Result {
            let expected = run_git(root, args)?;
            let actual = rgit(root, args)?;
            assert_eq!(
                base_lines(&actual),
                base_lines(&expected),
                "{hash}/{refs} {label} {args:?}"
            );
            Ok(())
        };
        // No upstream: C Git's fatal message, or nothing under whenAble.
        compare(&with(&["--base=auto", "-1"]), "no upstream")?;
        let mut when = vec!["-c", "format.useAutoBase=whenAble"];
        when.extend(with(&["-1"]));
        compare(&when, "no upstream whenAble")?;
        git(root, &["branch", "-q", "-u", "main"])?;
        for extra in [
            &["--base=auto", "-1"][..],
            &["--base=auto", "-2"],
            &["--base=auto", "-3"],
            &["--base=auto", "--cover-letter", "-2"],
            &["--base=HEAD~1", "--base=auto", "-1"],
            &["--base=auto", "--base=HEAD~1", "-1"],
            &["--base=auto", "--no-base", "-1"],
        ] {
            compare(&with(extra), "diverged upstream")?;
        }
        for config in [
            "format.useAutoBase=true",
            "format.useAutoBase=whenAble",
            "format.useAutoBase=WHENABLE",
            "format.useAutoBase=false",
            "format.useAutoBase=bogus",
        ] {
            for extra in [&["-1"][..], &["-3"], &["--no-base", "-1"]] {
                let mut args = vec!["-c", config];
                args.extend(with(extra));
                compare(&args, config)?;
            }
        }
        // The upstream on the series itself and behind the series.
        for upstream in ["topic~1", "topic", "main~1"] {
            git(root, &["branch", "-q", "-f", "up", upstream])?;
            git(root, &["branch", "-q", "-u", "up"])?;
            compare(&with(&["--base=auto", "-1"]), upstream)?;
            compare(&with(&["--base=auto", "-2"]), upstream)?;
        }
        // Unrelated history has no exact merge base.
        git(root, &["checkout", "-q", "--orphan", "lone"])?;
        git(root, &["rm", "-q", "-rf", "."])?;
        write(root, "x", "x\n")?;
        commit(root, "lone")?;
        git(root, &["branch", "-q", "-u", "main"])?;
        compare(&with(&["--base=auto", "-1"]), "unrelated")?;
        git(root, &["checkout", "-q", "--detach", "topic"])?;
        compare(&with(&["--base=auto", "-1"]), "detached")?;
        let mut when = vec!["-c", "format.useAutoBase=whenAble"];
        when.extend(with(&["-1"]));
        compare(&when, "detached whenAble")?;
    }
    Ok(())
}
