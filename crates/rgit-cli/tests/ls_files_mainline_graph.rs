//! PWR-503: differential oracles against black-box C Git for extended
//! `ls-files` listings, `cherry-pick`/`revert -m` (including `--no-commit`
//! sequences, recovery, failpoints and native APFS write gates), `merge-base`
//! modes, and `log`/`rev-list` graph filters. Every case runs for SHA-1 and
//! SHA-256 object formats and for files and reftable reference backends.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use tempfile::{TempDir, tempdir};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const HASHES: [&str; 2] = ["sha1", "sha256"];
const BACKENDS: [&str; 2] = ["files", "reftable"];

fn isolate(command: &mut Command, root: &Path) {
    command
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_COUNT", "0")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("RGIT_FAILPOINT")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .env("GIT_EDITOR", ":");
}

fn git_command(root: &Path) -> Command {
    let mut command = Command::new("git");
    isolate(&mut command, root);
    command
}

fn rgit_command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    isolate(&mut command, root);
    command.arg("-C").arg(root);
    command
}

fn git(root: &Path, args: &[&str]) -> Result<Output> {
    let output = git_command(root).args(args).output()?;
    assert!(output.status.success(), "git {args:?}: {output:?}");
    Ok(output)
}

fn rgit(root: &Path, args: &[&str]) -> Result<Output> {
    let mut cmd = rgit_command(root);
    cmd.args(args);
    crate::support::run_rgit_or_spawn(&mut cmd, &[])
}

fn text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn rev(root: &Path, name: &str) -> Result<String> {
    Ok(text(&git(root, &["rev-parse", name])?).trim().to_owned())
}

fn repository(hash: &str, backend: &str) -> Result<Option<TempDir>> {
    let dir = tempdir()?;
    let output = git_command(dir.path())
        .args(["init", "-q", "-b", "main", "--object-format", hash])
        .args(["--ref-format", backend])
        .output()?;
    if !output.status.success() {
        if std::env::var_os("CI").is_none() && backend == "reftable" {
            eprintln!("SKIP {hash}/{backend}: C Git has no reftable support");
            return Ok(None);
        }
        return Err(format!("init {hash}/{backend}: {output:?}").into());
    }
    git(dir.path(), &["config", "commit.gpgsign", "false"])?;
    Ok(Some(dir))
}

/// Two independent repositories built by the same script: one is mutated
/// by rgit, the other by C Git as the oracle.
fn pair(hash: &str, backend: &str) -> Result<Option<(TempDir, TempDir)>> {
    match (repository(hash, backend)?, repository(hash, backend)?) {
        (Some(a), Some(b)) => Ok(Some((a, b))),
        _ => Ok(None),
    }
}

fn write(root: &Path, name: &str, data: &[u8]) -> Result {
    let path = root.join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, data)?;
    Ok(())
}

/// Commit at a distinct timestamp so date-ordered walks are deterministic.
fn commit_at(root: &Path, time: u64, files: &[(&str, &[u8])], message: &str) -> Result {
    for (name, data) in files {
        write(root, name, data)?;
        git(root, &["add", "--", name])?;
    }
    let date = format!("{time} +0000");
    let output = git_command(root)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .args(["commit", "-q", "--allow-empty", "-m", message])
        .output()?;
    assert!(output.status.success(), "commit {message}: {output:?}");
    Ok(())
}

fn merge_at(root: &Path, time: u64, branch: &str, message: &str) -> Result {
    let date = format!("{time} +0000");
    let output = git_command(root)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .args(["merge", "-q", "--no-ff", "--no-edit", "-m", message, branch])
        .output()?;
    assert!(output.status.success(), "merge {branch}: {output:?}");
    Ok(())
}

/// Run the same arguments through both tools on one repository and require
/// identical exit codes and standard output.
fn same(root: &Path, args: &[&str]) -> Result {
    same_in(root, root, args)
}

fn same_in(root: &Path, cwd: &Path, args: &[&str]) -> Result {
    let expected = git_command(cwd).args(args).output()?;
    let mut actual = Command::new(env!("CARGO_BIN_EXE_rgit"));
    isolate(&mut actual, root);
    let actual = actual.arg("-C").arg(cwd).args(args).output()?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?} in {}: rgit stderr {} / git stderr {}",
        cwd.display(),
        String::from_utf8_lossy(&actual.stderr),
        String::from_utf8_lossy(&expected.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&actual.stdout),
        String::from_utf8_lossy(&expected.stdout),
        "{args:?} in {}",
        cwd.display()
    );
    Ok(())
}

// ---------------------------------------------------------------- ls-files

fn listing_fixture(root: &Path) -> Result {
    commit_at(
        root,
        1_700_000_100,
        &[
            (".gitignore", b"*.log\n"),
            (
                ".gitattributes",
                b"*.txt text eol=crlf\n*.bin -text\nauto* text=auto\nlf.* eol=lf\n",
            ),
            ("crlf.txt", b"a\r\n"),
            ("mixed", b"a\r\nb\n"),
            ("noeol", b"a"),
            ("empty", b""),
            ("lone-cr", b"a\rb"),
            ("bin.dat", b"\0bin"),
            ("u.bin", b"t\n"),
            ("autox", b"x\n"),
            ("lf.c", b"x\n"),
            ("d/e/f.txt", b"x\n"),
            ("mod", b"m\n"),
            ("del", b"del\n"),
            ("sub/k", b"z\n"),
            ("dir with space/\u{fc}.txt", b"unicode\n"),
        ],
        "init",
    )?;
    write(root, "d/g.log", b"y\n")?;
    git(root, &["add", "-f", "d/g.log"])?;
    git(root, &["commit", "-q", "-m", "forced"])?;
    write(root, "mod", b"changed\n")?;
    fs::remove_file(root.join("del"))?;
    write(root, "d/other.txt", b"o\n")?;
    write(root, "other.log", b"o2\n")?;
    write(root, "newdir/q", b"q\n")?;
    write(root, "ign/i.log", b"i\n")?;
    fs::create_dir_all(root.join("empty-dir/inner"))?;
    fs::remove_dir_all(root.join("sub"))?;
    write(root, "sub", b"killer\n")?;
    write(root, "excludes", b"*.txt\n!d/other.txt\n")?;
    Ok(())
}

#[test]
fn ls_files_extended_flags_match_c_git() -> Result {
    let cases: &[&[&str]] = &[
        &[],
        &["-t"],
        &["-v"],
        &["-c", "-o", "-m", "-d"],
        &["-t", "-c", "-o", "-m", "-d", "-k"],
        &["-k"],
        &["--killed", "-t"],
        &["-s"],
        &["-s", "--abbrev"],
        &["-s", "--abbrev=10"],
        &["--stage", "-t", "--abbrev=12"],
        &["-o"],
        &["-o", "--directory"],
        &["-o", "--directory", "--no-empty-directory"],
        &["-o", "--exclude-standard"],
        &["-o", "--exclude-standard", "--directory"],
        &["-o", "--exclude=*.txt"],
        &["-o", "-x", "*.txt", "-x", "!d/other.txt"],
        &["-o", "-i", "--exclude=*.log"],
        &["-c", "-i", "--exclude-standard"],
        &["-o", "--exclude-from=.gitignore"],
        &["-o", "-X", "excludes"],
        &["-o", "--exclude-from=.gitignore", "--exclude=*.txt"],
        &["-o", "--exclude-standard", "--exclude=!other.log"],
        &["--eol"],
        &["--eol", "-o"],
        &["-m", "-d"],
        &["-d", "-t"],
        &["-c", "--deleted"],
        &["-z", "-o", "-c"],
        &["-t", "-z"],
        &["--full-name"],
        &["-o", "--", "d"],
        &["-c", "*.txt"],
        // Refusals must match C Git's exit status.
        &["-i"],
        &["-i", "-o"],
    ];
    for hash in HASHES {
        for backend in BACKENDS {
            let Some(repo) = repository(hash, backend)? else {
                continue;
            };
            let root = repo.path();
            listing_fixture(root)?;
            for args in cases {
                let mut full = vec!["ls-files"];
                full.extend_from_slice(args);
                same(root, &full)?;
            }
            // Refusal diagnostics are verbatim.
            for args in [["ls-files", "-i"].as_slice(), &["ls-files", "-i", "-o"]] {
                let expected = git_command(root).args(args).output()?;
                let actual = rgit(root, args)?;
                assert_eq!(actual.stderr, expected.stderr, "{args:?}");
            }
            // Subdirectory display, --full-name overrides, and pathspecs
            // relative to the -C directory.
            let sub = root.join("d");
            for args in [
                &["ls-files"][..],
                &["ls-files", "--full-name"],
                &["ls-files", "-o"],
                &["ls-files", "-o", "--full-name"],
                &["ls-files", "../crlf.txt"],
                &["ls-files", "-t", "-m", "-d", ".."],
                &["ls-files", "-s", "--full-name", ".."],
                &["ls-files", "-o", "--exclude-standard", ".."],
                &["ls-files", "--eol", "e"],
            ] {
                same_in(root, &sub, args)?;
            }
        }
    }
    Ok(())
}

#[test]
fn ls_files_unmerged_and_assume_unchanged_tags_match_c_git() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let Some(repo) = repository(hash, backend)? else {
                continue;
            };
            let root = repo.path();
            commit_at(
                root,
                1_700_000_100,
                &[("f", b"base\n"), ("g", b"g\n")],
                "base",
            )?;
            git(root, &["checkout", "-q", "-b", "side"])?;
            commit_at(root, 1_700_000_200, &[("f", b"side\n")], "side")?;
            git(root, &["checkout", "-q", "main"])?;
            commit_at(root, 1_700_000_300, &[("f", b"main\n")], "main")?;
            let merge = git_command(root).args(["merge", "-q", "side"]).output()?;
            assert_eq!(merge.status.code(), Some(1), "{merge:?}");
            git(root, &["update-index", "--assume-unchanged", "g"])?;
            for args in [
                &["ls-files", "-u"][..],
                &["ls-files", "-t", "-u"],
                &["ls-files", "-s"],
                &["ls-files", "-t", "-s"],
                &["ls-files", "-v"],
                &["ls-files", "-v", "-u"],
                &["ls-files", "-m"],
                &["ls-files", "-t"],
                &["ls-files", "-u", "--abbrev=9"],
            ] {
                same(root, args)?;
            }
        }
    }
    Ok(())
}

// --------------------------------------------------------------- merge-base

/// `a - b - c - d (main)`, `b - e - e2 (x)`, `c - f - M(y; f, e2) - g (y)`,
/// plus a criss-cross pair `p`/`q` with two best common ancestors.
fn graph_fixture(root: &Path) -> Result {
    commit_at(root, 1_700_000_100, &[("a", b"a\n")], "a")?;
    commit_at(root, 1_700_000_200, &[("b", b"b\n")], "b")?;
    git(root, &["branch", "b1"])?;
    commit_at(root, 1_700_000_300, &[("c", b"c\n")], "c")?;
    git(root, &["branch", "b2"])?;
    commit_at(root, 1_700_000_400, &[("d", b"d\n")], "d")?;
    git(root, &["checkout", "-q", "-b", "x", "b1"])?;
    commit_at(root, 1_700_000_500, &[("e", b"e\n")], "e")?;
    commit_at(root, 1_700_000_600, &[("e2", b"e2\n")], "e2")?;
    git(root, &["checkout", "-q", "-b", "y", "b2"])?;
    commit_at(root, 1_700_000_700, &[("f", b"f\n")], "f")?;
    merge_at(root, 1_700_000_800, "x", "Merge x into y")?;
    // An equivalent change to main's d, for patch-id filters.
    commit_at(root, 1_700_000_900, &[("d", b"d\n")], "d again")?;
    commit_at(root, 1_700_001_000, &[("g", b"g\n")], "g")?;
    // Criss-cross: p and q each merge the other's first commit.
    git(root, &["checkout", "-q", "-b", "p", "b2"])?;
    commit_at(root, 1_700_001_100, &[("p1", b"p1\n")], "p1")?;
    git(root, &["checkout", "-q", "-b", "q", "b2"])?;
    commit_at(root, 1_700_001_200, &[("q1", b"q1\n")], "q1")?;
    git(root, &["branch", "q-first"])?;
    merge_at(root, 1_700_001_300, "p", "q merges p")?;
    git(root, &["checkout", "-q", "p"])?;
    merge_at(root, 1_700_001_400, "q-first", "p merges q")?;
    git(root, &["checkout", "-q", "main"])?;
    Ok(())
}

fn sorted_lines(output: &Output) -> Vec<String> {
    let mut lines: Vec<String> = text(output).lines().map(str::to_owned).collect();
    lines.sort();
    lines
}

#[test]
fn merge_base_modes_match_c_git() -> Result {
    let exact: &[&[&str]] = &[
        &["main", "y"],
        &["main", "x", "y"],
        &["-a", "main", "x", "y"],
        &["--all", "y", "main"],
        &["--octopus", "main", "x", "y"],
        &["--octopus", "main"],
        &["--octopus"],
        &["--octopus", "-a", "main", "x", "y", "b2"],
        &["--independent", "main", "x", "y", "b1", "b2"],
        &["--independent", "main"],
        &["--independent", "y", "x"],
        &["--independent", "x", "y", "y", "main"],
        &["--independent"],
        &["--is-ancestor", "b1", "main"],
        &["--is-ancestor", "main", "b1"],
    ];
    let unordered: &[&[&str]] = &[
        &["-a", "p", "q"],
        &["--octopus", "-a", "p", "q"],
        &["--octopus", "-a", "p", "q", "main"],
    ];
    for hash in HASHES {
        for backend in BACKENDS {
            let Some(repo) = repository(hash, backend)? else {
                continue;
            };
            let root = repo.path();
            graph_fixture(root)?;
            for args in exact {
                let mut full = vec!["merge-base"];
                full.extend_from_slice(args);
                same(root, &full)?;
            }
            for args in unordered {
                let mut full = vec!["merge-base"];
                full.extend_from_slice(args);
                let expected = git_command(root).args(&full).output()?;
                let actual = rgit(root, &full)?;
                assert_eq!(actual.status.code(), expected.status.code(), "{full:?}");
                assert_eq!(sorted_lines(&actual), sorted_lines(&expected), "{full:?}");
            }
        }
    }
    Ok(())
}

#[test]
fn merge_base_fork_point_reads_reflogs_on_both_backends() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let Some(repo) = repository(hash, backend)? else {
                continue;
            };
            let root = repo.path();
            commit_at(root, 1_700_000_100, &[("a", b"a\n")], "a")?;
            commit_at(root, 1_700_000_200, &[("b", b"b\n")], "b")?;
            git(root, &["branch", "up"])?;
            git(root, &["checkout", "-q", "up"])?;
            commit_at(root, 1_700_000_300, &[("u1", b"u1\n")], "u1")?;
            commit_at(root, 1_700_000_400, &[("u2", b"u2\n")], "u2")?;
            git(root, &["checkout", "-q", "-b", "topic"])?;
            commit_at(root, 1_700_000_500, &[("t1", b"t1\n")], "t1")?;
            // Rewrite upstream: the fork point survives only in its reflog.
            git(root, &["checkout", "-q", "up"])?;
            git(root, &["reset", "-q", "--hard", "HEAD~2"])?;
            commit_at(root, 1_700_000_600, &[("u3", b"u3\n")], "u3")?;
            git(root, &["checkout", "-q", "main"])?;
            let u2 = rev(root, "topic~1")?;
            let fork = rgit(root, &["merge-base", "--fork-point", "up", "topic"])?;
            assert_eq!(text(&fork).trim(), u2, "{fork:?}");
            for args in [
                &["merge-base", "--fork-point", "up", "topic"][..],
                &["merge-base", "--fork-point", "refs/heads/up", "topic"],
                &["merge-base", "--fork-point", "up"],
                &["merge-base", "--fork-point", "main", "topic"],
                &["merge-base", "--fork-point", "topic", "up"],
                &["merge-base", "up", "topic"],
                &["merge-base", "--fork-point", "nope", "topic"],
            ] {
                same(root, args)?;
            }
            let expected = git_command(root)
                .args(["merge-base", "--fork-point", "nope", "topic"])
                .output()?;
            let actual = rgit(root, &["merge-base", "--fork-point", "nope", "topic"])?;
            assert_eq!(actual.stderr, expected.stderr);
            // Without reflog entries only the current value is a candidate.
            git(
                root,
                &[
                    "reflog",
                    "expire",
                    "--expire=now",
                    "--expire-unreachable=now",
                    "up",
                ],
            )?;
            same(root, &["merge-base", "--fork-point", "up", "topic"])?;
        }
    }
    Ok(())
}

// ------------------------------------------------------ log/rev-list graphs

#[test]
fn rev_list_and_log_graph_filters_match_c_git() -> Result {
    let rev_list: &[&[&str]] = &[
        &["--first-parent", "y"],
        &["--merges", "y"],
        &["--no-merges", "y"],
        &["--min-parents=2", "y"],
        &["--max-parents=1", "y"],
        &["--max-parents=0", "y"],
        &["--min-parents=2", "--no-min-parents", "y"],
        &["--max-parents=1", "--no-max-parents", "y"],
        &["--merges", "--no-merges", "y"],
        &["--merges", "--min-parents=1", "y"],
        &["--min-parents=1", "--max-parents=1", "--all"],
        &["--ancestry-path", "b1..y"],
        &["--ancestry-path", "b2..y"],
        &["--ancestry-path=x", "b1..y"],
        &["--ancestry-path=b2", "b1..y"],
        &["--ancestry-path=x", "--ancestry-path=b2", "b1..y"],
        &["--ancestry-path", "^b1", "^b2", "y"],
        &["--ancestry-path", "y"],
        &["--ancestry-path=nope", "b1..y"],
        &["--cherry-pick", "main...y"],
        &["--cherry-pick", "--left-right", "main...y"],
        &["--cherry-mark", "main...y"],
        &["--cherry", "main...y"],
        &["--left-only", "main...y"],
        &["--right-only", "main...y"],
        &["--left-only", "--cherry-pick", "main...y"],
        &["--right-only", "--cherry-mark", "main...y"],
        &["--boundary", "main..y"],
        &["--boundary", "--left-right", "main...y"],
        &["--boundary", "-n", "2", "main..y"],
        &["--boundary", "--no-merges", "main..y"],
        &["--boundary", "--merges", "main..y"],
        &["--boundary", "--ancestry-path", "b2..y"],
        &["--boundary", "--first-parent", "b1..y"],
        &["--boundary", "--left-only", "main...y"],
        &["--boundary", "--right-only", "main...y"],
        &["--boundary", "--skip", "1", "main..y"],
        &["--boundary", "--cherry", "main...y"],
        &["--boundary", "--reverse", "main..y"],
        &["--boundary", "--count", "main..y"],
        &["--boundary", "-n", "1", "y"],
        &["--boundary", "^b1", "^b2", "y"],
        &["--count", "--cherry", "main...y"],
    ];
    let log: &[&[&str]] = &[
        &["--oneline", "--first-parent", "y"],
        &["--oneline", "--min-parents=2", "y"],
        &["--oneline", "--max-parents=0", "y"],
        &["--oneline", "--no-merges", "--no-max-parents", "y"],
        &["--oneline", "--ancestry-path", "b1..y"],
        &["--oneline", "--ancestry-path=x", "b1..y"],
        &["--oneline", "--boundary", "main..y"],
        &["--oneline", "--boundary", "--left-right", "main...y"],
        &["--oneline", "--left-right", "main...y"],
        &["--oneline", "--cherry", "main...y"],
        &["--oneline", "--cherry-mark", "main...y"],
        &["--oneline", "--cherry-pick", "main...y"],
        &["--oneline", "--left-only", "main...y"],
        &["--oneline", "--right-only", "--no-merges", "main...y"],
        &["--format=%h %s", "--boundary", "main..y"],
        &["--format=%h", "--left-right", "main...y"],
        &["--boundary", "-n", "1", "main..y"],
        &["--cherry", "main...y"],
        &["--oneline", "--boundary", "--reverse", "main..y"],
    ];
    for hash in HASHES {
        for backend in BACKENDS {
            let Some(repo) = repository(hash, backend)? else {
                continue;
            };
            let root = repo.path();
            graph_fixture(root)?;
            for args in rev_list {
                let mut full = vec!["rev-list"];
                full.extend_from_slice(args);
                if args.contains(&"--boundary") && !args.contains(&"--count") {
                    same_boundary_set(root, &full)?;
                } else {
                    same(root, &full)?;
                }
            }
            for args in log {
                let mut full = vec!["log", "--no-decorate"];
                full.extend_from_slice(args);
                same(root, &full)?;
            }
        }
    }
    Ok(())
}

/// Listed commits keep their exact order; boundary (`-`) rows compare as a
/// set because C Git's order among several of them is not graph-defined.
fn same_boundary_set(root: &Path, args: &[&str]) -> Result {
    let expected = git_command(root).args(args).output()?;
    let actual = rgit(root, args)?;
    assert_eq!(actual.status.code(), expected.status.code(), "{args:?}");
    let split = |output: &Output| {
        let (mut boundary, listed): (Vec<String>, Vec<String>) = text(output)
            .lines()
            .map(str::to_owned)
            .partition(|line| line.starts_with('-'));
        boundary.sort();
        (listed, boundary)
    };
    assert_eq!(split(&actual), split(&expected), "{args:?}");
    Ok(())
}

// ------------------------------------------- cherry-pick / revert --mainline

/// `base` with file `f`; `side` changes `s` and `f`'s second line; `main`
/// adds `m`; `M` merges side into main; `N` is a second merge on `main`
/// whose side change conflicts with `target`.
fn mainline_fixture(root: &Path) -> Result {
    commit_at(
        root,
        1_700_000_100,
        &[("f", b"1\n2\n3\n"), ("mapped", b"mapped contents\n")],
        "base",
    )?;
    git(root, &["branch", "target"])?;
    git(root, &["checkout", "-q", "-b", "side"])?;
    commit_at(
        root,
        1_700_000_200,
        &[("s", b"s\n"), ("f", b"1\nside\n3\n")],
        "side",
    )?;
    git(root, &["checkout", "-q", "main"])?;
    commit_at(root, 1_700_000_300, &[("m", b"m\n")], "main work")?;
    merge_at(root, 1_700_000_400, "side", "Merge side")?;
    git(root, &["checkout", "-q", "-b", "side2", "target"])?;
    commit_at(root, 1_700_000_500, &[("c", b"from side2\n")], "side2")?;
    git(root, &["checkout", "-q", "main"])?;
    merge_at(root, 1_700_000_600, "side2", "Merge side2")?;
    git(root, &["checkout", "-q", "target"])?;
    commit_at(
        root,
        1_700_000_700,
        &[("c", b"target version\n")],
        "target c",
    )?;
    Ok(())
}

fn same_state(a: &Path, b: &Path, what: &str) -> Result {
    for name in ["HEAD", "HEAD^{tree}"] {
        assert_eq!(rev(a, name)?, rev(b, name)?, "{what}: {name}");
    }
    assert_eq!(
        text(&git(a, &["write-tree"])?),
        text(&git(b, &["write-tree"])?),
        "{what}: index tree"
    );
    assert_eq!(
        text(&git(a, &["log", "-3", "--format=%H %P%n%an %ae %ad%n%B"])?),
        text(&git(b, &["log", "-3", "--format=%H %P%n%an %ae %ad%n%B"])?),
        "{what}: log"
    );
    assert_eq!(
        text(&git(a, &["status", "--porcelain"])?),
        text(&git(b, &["status", "--porcelain"])?),
        "{what}: status"
    );
    Ok(())
}

fn no_sequence(root: &Path) -> Result {
    for name in [
        "rgit-integration",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "index.lock",
    ] {
        assert!(!root.join(".git").join(name).exists(), "{name} remains");
    }
    Ok(())
}

#[test]
fn mainline_replays_match_c_git() -> Result {
    let cases: &[&[&str]] = &[
        &["cherry-pick", "-m", "1", "main~1"],
        &["cherry-pick", "--mainline", "2", "main~1"],
        &["cherry-pick", "-m", "2", "-m", "1", "main~1"],
        &["cherry-pick", "-m", "1", "side"],
        &["revert", "-m", "1", "main~1"],
        &["revert", "-m", "2", "main~1"],
        &["revert", "-m", "1", "side"],
    ];
    for hash in HASHES {
        for backend in BACKENDS {
            for args in cases {
                let Some((actual, expected)) = pair(hash, backend)? else {
                    continue;
                };
                let (a, b) = (actual.path(), expected.path());
                mainline_fixture(a)?;
                mainline_fixture(b)?;
                let start = if args[0] == "revert" {
                    "main"
                } else {
                    "target"
                };
                git(a, &["checkout", "-q", start])?;
                git(b, &["checkout", "-q", start])?;
                let output = rgit(a, args)?;
                assert!(output.status.success(), "{args:?}: {output:?}");
                let oracle = git_command(b).args(*args).output()?;
                assert!(oracle.status.success(), "{args:?}: {oracle:?}");
                same_state(a, b, &format!("{hash}/{backend} {args:?}"))?;
                no_sequence(a)?;
            }
        }
    }
    Ok(())
}

#[test]
fn mainline_refusals_match_c_git_before_any_write() -> Result {
    let cases: &[&[&str]] = &[
        &["cherry-pick", "main~1"],
        &["cherry-pick", "-m", "3", "main~1"],
        &["cherry-pick", "-m", "2", "side"],
        &["revert", "main~1"],
        &["revert", "-m", "2", "side"],
        &["cherry-pick", "-m", "1", "side", "main~1", "-m", "3"],
    ];
    for hash in HASHES {
        for backend in BACKENDS {
            let Some((actual, expected)) = pair(hash, backend)? else {
                continue;
            };
            let (a, b) = (actual.path(), expected.path());
            mainline_fixture(a)?;
            mainline_fixture(b)?;
            let head = rev(a, "HEAD")?;
            let index = fs::read(a.join(".git/index"))?;
            for args in cases {
                let output = rgit(a, args)?;
                let oracle = git_command(b).args(*args).output()?;
                assert_eq!(output.status.code(), Some(128), "{args:?}: {output:?}");
                assert_eq!(oracle.status.code(), Some(128), "{args:?}: {oracle:?}");
                if args.len() <= 4 {
                    assert_eq!(
                        String::from_utf8_lossy(&output.stderr),
                        String::from_utf8_lossy(&oracle.stderr),
                        "{args:?}"
                    );
                }
                assert_eq!(rev(a, "HEAD")?, head, "{args:?}");
                assert_eq!(fs::read(a.join(".git/index"))?, index, "{args:?}");
                no_sequence(a)?;
                for cleanup in [&["cherry-pick", "--abort"][..], &["revert", "--abort"]] {
                    git_command(b).args(cleanup).output()?;
                }
                git(b, &["reset", "-q", "--hard", "target"])?;
            }
            // A zero mainline is an argument error in both tools.
            let zero = rgit(a, &["cherry-pick", "-m", "0", "main~1"])?;
            assert!(!zero.status.success());
            assert_eq!(rev(a, "HEAD")?, head);
        }
    }
    Ok(())
}

/// Stop a two-merge `-m 1` sequence on its second commit's conflict.
fn stopped_sequence(root: &Path, git_oracle: bool, no_commit: bool) -> Result<Output> {
    let mut args = vec!["cherry-pick", "-m", "1"];
    if no_commit {
        args.push("-n");
    }
    args.extend(["main~1", "main"]);
    let output = if git_oracle {
        git_command(root).args(&args).output()?
    } else {
        rgit(root, &args)?
    };
    assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
    Ok(output)
}

#[test]
fn mainline_sequences_continue_skip_and_abort_like_c_git() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            for no_commit in [false, true] {
                for recovery in ["--continue", "--skip", "--abort"] {
                    let Some((actual, expected)) = pair(hash, backend)? else {
                        continue;
                    };
                    let (a, b) = (actual.path(), expected.path());
                    mainline_fixture(a)?;
                    mainline_fixture(b)?;
                    let original = rev(a, "HEAD")?;
                    stopped_sequence(a, false, no_commit)?;
                    stopped_sequence(b, true, no_commit)?;
                    // The mainline choice and no-commit mode persist.
                    let journal = fs::read(a.join(".git/rgit-integration"))?;
                    assert!(journal.starts_with(b"rgit integration 7\n"));
                    // Reftable C Git keeps CHERRY_PICK_HEAD in the stack.
                    if backend == "files" {
                        assert_eq!(
                            a.join(".git/CHERRY_PICK_HEAD").exists(),
                            b.join(".git/CHERRY_PICK_HEAD").exists(),
                            "no_commit={no_commit}"
                        );
                    }
                    assert_eq!(a.join(".git/CHERRY_PICK_HEAD").exists(), !no_commit);
                    if recovery == "--continue" {
                        for root in [a, b] {
                            write(root, "c", b"resolved\n")?;
                            git(root, &["add", "c"])?;
                        }
                    }
                    let output = rgit(a, &["cherry-pick", recovery])?;
                    let oracle = git_command(b).args(["cherry-pick", recovery]).output()?;
                    assert_eq!(
                        output.status.code(),
                        oracle.status.code(),
                        "{recovery}: {output:?}"
                    );
                    if no_commit && recovery == "--continue" {
                        // C Git refuses to continue a -n sequence because the
                        // staged earlier steps look like local changes.
                        assert!(a.join(".git/rgit-integration").exists());
                        assert!(rgit(a, &["cherry-pick", "--quit"])?.status.success());
                        assert_eq!(oracle.status.code(), Some(128), "{oracle:?}");
                        assert!(
                            String::from_utf8_lossy(&oracle.stderr)
                                .contains("would be overwritten by cherry-pick")
                        );
                    } else {
                        assert!(oracle.status.success(), "{recovery}: {oracle:?}");
                    }
                    let what = format!("{hash}/{backend} -n={no_commit} {recovery}");
                    same_state(a, b, &what)?;
                    if no_commit || recovery == "--abort" {
                        assert_eq!(rev(a, "HEAD")?, original, "{what}");
                    }
                    no_sequence(a)?;
                }
            }
        }
    }
    Ok(())
}

#[test]
fn no_commit_sequences_stage_without_moving_head() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            for args in [
                &["cherry-pick", "-n", "-m", "1", "main~1"][..],
                &["cherry-pick", "--no-commit", "side", "main~2"],
                &["revert", "-n", "-m", "2", "main~1"],
            ] {
                let Some((actual, expected)) = pair(hash, backend)? else {
                    continue;
                };
                let (a, b) = (actual.path(), expected.path());
                mainline_fixture(a)?;
                mainline_fixture(b)?;
                let start = if args[0] == "revert" {
                    "main"
                } else {
                    "target"
                };
                git(a, &["checkout", "-q", start])?;
                git(b, &["checkout", "-q", start])?;
                let head = rev(a, "HEAD")?;
                let output = rgit(a, args)?;
                assert!(output.status.success(), "{args:?}: {output:?}");
                let oracle = git_command(b).args(args).output()?;
                assert!(oracle.status.success(), "{args:?}: {oracle:?}");
                assert_eq!(rev(a, "HEAD")?, head);
                same_state(a, b, &format!("{hash}/{backend} {args:?}"))?;
                if args[0] == "revert" {
                    assert_eq!(rev(a, "REVERT_HEAD")?, rev(b, "REVERT_HEAD")?);
                    assert!(rgit(a, &["revert", "--quit"])?.status.success());
                }
                no_sequence(a)?;
            }
        }
    }
    Ok(())
}

#[test]
#[cfg(debug_assertions)]
fn interrupted_mainline_replays_recover_through_the_journal() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            for (point, recovery) in [
                ("integration.before-checkout", "--abort"),
                ("integration.after-index", "--continue"),
                ("integration.after-ref", "--continue"),
                ("integration.after-index", "--abort"),
            ] {
                for kind in ["cherry-pick", "revert"] {
                    let Some((actual, expected)) = pair(hash, backend)? else {
                        continue;
                    };
                    let (a, b) = (actual.path(), expected.path());
                    mainline_fixture(a)?;
                    mainline_fixture(b)?;
                    let (start, commit) = if kind == "revert" {
                        ("main", "main~1")
                    } else {
                        ("target", "main~1")
                    };
                    git(a, &["checkout", "-q", start])?;
                    git(b, &["checkout", "-q", start])?;
                    let original = rev(a, "HEAD")?;
                    let args = [kind, "-m", "1", commit];
                    let interrupted = rgit_command(a)
                        .args(args)
                        .env("RGIT_FAILPOINT", format!("{point}:error"))
                        .output()?;
                    assert_eq!(interrupted.status.code(), Some(128), "{interrupted:?}");
                    assert!(String::from_utf8_lossy(&interrupted.stderr).contains(point));
                    assert!(a.join(".git/rgit-integration").is_file());
                    let journal = fs::read(a.join(".git/rgit-integration"))?;
                    assert!(journal.starts_with(b"rgit integration 7\n"));
                    let output = rgit(a, &[kind, recovery])?;
                    assert!(output.status.success(), "{point} {recovery}: {output:?}");
                    if recovery == "--abort" {
                        assert_eq!(rev(a, "HEAD")?, original);
                        assert_eq!(text(&git(a, &["status", "--porcelain"])?), "");
                    } else {
                        let oracle = git_command(b).args(args).output()?;
                        assert!(oracle.status.success(), "{oracle:?}");
                        same_state(a, b, &format!("{hash}/{backend} {kind} {point}"))?;
                    }
                    no_sequence(a)?;
                }
            }
        }
    }
    Ok(())
}

#[test]
#[cfg(debug_assertions)]
fn crashed_no_commit_resolution_keeps_its_lock_and_resumes() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let Some((actual, expected)) = pair(hash, backend)? else {
                continue;
            };
            let (a, b) = (actual.path(), expected.path());
            mainline_fixture(a)?;
            mainline_fixture(b)?;
            let head = rev(a, "HEAD")?;
            stopped_sequence(a, false, true)?;
            stopped_sequence(b, true, true)?;
            for root in [a, b] {
                write(root, "c", b"resolved\n")?;
                git(root, &["add", "c"])?;
            }
            let crashed = rgit_command(a)
                .args(["cherry-pick", "--continue"])
                .env("RGIT_FAILPOINT", "integration.no-commit-before-advance")
                .output()?;
            assert!(!crashed.status.success(), "{crashed:?}");
            // A live successor can claim the abandoned inode immediately.
            assert!(!a.join(".git/worktrees.rgit.lock").exists());
            let stale = a.join(".git/.guard-worktrees.rgit");
            let live_writer = fs::File::open(&stale)?;
            live_writer.try_lock()?;
            let index_lock = a.join(".git/index.lock");
            let refused = rgit(a, &["cherry-pick", "--continue"])?;
            assert_eq!(refused.status.code(), Some(128), "{refused:?}");
            live_writer.unlock()?;
            drop(live_writer);
            if index_lock.exists() {
                fs::remove_file(index_lock)?;
            }
            let resumed = rgit(a, &["cherry-pick", "--continue"])?;
            // Recovery must still refuse to overwrite the staged resolution.
            let oracle = git_command(b)
                .args(["cherry-pick", "--continue"])
                .output()?;
            assert_eq!(oracle.status.code(), Some(128), "{oracle:?}");
            assert_eq!(resumed.status.code(), oracle.status.code(), "{resumed:?}");
            assert!(rgit(a, &["cherry-pick", "--quit"])?.status.success());
            assert_eq!(rev(a, "HEAD")?, head);
            same_state(a, b, &format!("{hash}/{backend} crashed -n continue"))?;
            no_sequence(a)?;
        }
    }
    Ok(())
}

#[test]
#[cfg(target_os = "macos")]
fn native_apfs_mainline_replays_detect_live_and_final_unmapped_changes() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for hash in HASHES {
        for backend in BACKENDS {
            for phase in ["live", "final-unmap"] {
                for (kind, start, flags) in [
                    ("cherry-pick", "target", &["-m", "1"][..]),
                    ("revert", "main", &["-m", "1"]),
                    ("cherry-pick", "target", &["-n", "-m", "2"]),
                ] {
                    let Some(repo) = repository(hash, backend)? else {
                        continue;
                    };
                    let root = repo.path();
                    mainline_fixture(root)?;
                    git(root, &["checkout", "-q", start])?;
                    let head = rev(root, "HEAD")?;
                    let orig_head = fs::read(root.join(".git/ORIG_HEAD")).ok();
                    let body = fs::read(root.join("mapped"))?;
                    let index = fs::read(root.join(".git/index"))?;
                    let mut command = Command::new("python3");
                    isolate(&mut command, root);
                    let output = command
                        .arg(&helper)
                        .arg(root)
                        .arg(phase)
                        .arg("::command::")
                        .arg(env!("CARGO_BIN_EXE_rgit"))
                        .arg("-C")
                        .arg(root)
                        .arg(kind)
                        .args(flags)
                        .arg("main~1")
                        .output()?;
                    assert!(output.status.success(), "{output:?}");
                    let evidence = std::str::from_utf8(&output.stdout)?;
                    if evidence.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                        eprintln!("{evidence}");
                        continue;
                    }
                    assert!(evidence.contains("STATUS PASS APFS"), "{evidence}");
                    let diagnostic: String = b"local changes or an obstruction at mapped"
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect();
                    assert!(
                        evidence
                            .lines()
                            .any(|line| line.starts_with("RESULT 128 ")
                                && line.contains(&diagnostic)),
                        "{evidence}"
                    );
                    assert_eq!(
                        fs::read(root.join("mapped"))?,
                        body.iter().map(|b| b ^ 1).collect::<Vec<_>>()
                    );
                    assert_eq!(fs::read(root.join(".git/index"))?, index);
                    assert_eq!(head, rev(root, "HEAD")?);
                    assert_eq!(fs::read(root.join(".git/ORIG_HEAD")).ok(), orig_head);
                    for name in [
                        "rgit-integration",
                        "CHERRY_PICK_HEAD",
                        "REVERT_HEAD",
                        "index.lock",
                        "HEAD.lock",
                    ] {
                        assert!(!root.join(".git").join(name).exists(), "{name}");
                    }
                    eprintln!("PASS native APFS {kind} {flags:?} {hash}/{backend} {phase}");
                }
            }
        }
    }
    Ok(())
}

#[test]
#[cfg(not(target_os = "macos"))]
fn native_apfs_mainline_replays_detect_live_and_final_unmapped_changes() {
    eprintln!("SKIP cherry-pick/revert -m live/final-unmap requires native APFS");
}
