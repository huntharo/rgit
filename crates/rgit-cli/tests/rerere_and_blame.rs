//! Differential C Git fixtures for rerere auto-staging and notices, and for
//! blame's ignore-revision, whitespace, move, copy, contents and formatting
//! options.
#![forbid(unsafe_code)]

#[cfg(debug_assertions)]
#[allow(unused_imports)]
use crate::lifecycle_support;

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const FORMATS: [(&str, &str); 4] = [
    ("sha1", "files"),
    ("sha1", "reftable"),
    ("sha256", "files"),
    ("sha256", "reftable"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tool {
    Git,
    Rgit,
}

/// Both implementations run with host configuration isolated and a fixed
/// identity, clock zone and locale.
fn command(tool: Tool, root: &Path) -> Command {
    let mut command = match tool {
        Tool::Git => {
            let mut command = Command::new("git");
            command.current_dir(root);
            command
        }
        Tool::Rgit => {
            let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
            command.arg("-C").arg(root);
            command
        }
    };
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_COUNT", "0")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_EDITOR", "true")
        .env("TZ", "UTC")
        .env("LC_ALL", "C");
    command
}

fn run_with(tool: Tool, root: &Path, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut command = command(tool, root);
    command.args(args);
    if input.is_empty() {
        return Ok(command.stdin(Stdio::null()).output()?);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().ok_or("stdin")?.write_all(input)?;
    Ok(child.wait_with_output()?)
}

fn run(tool: Tool, root: &Path, args: &[&str]) -> Result<Output> {
    run_with(tool, root, args, b"")
}

fn ok(tool: Tool, root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = run(tool, root, args)?;
    assert!(
        output.status.success(),
        "{tool:?} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    ok(Tool::Git, root, args)
}

fn rgit(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    ok(Tool::Rgit, root, args)
}

fn init(root: &Path, hash: &str, backend: &str) -> Result<bool> {
    let mut args = vec!["init", "-q", "-b", "main", "--object-format", hash];
    if backend == "reftable" {
        args.push("--ref-format=reftable");
    }
    let output = run(Tool::Git, root, &args)?;
    if backend == "reftable" && String::from_utf8_lossy(&output.stderr).contains("unknown option") {
        eprintln!("SKIP {hash}/{backend}: C Git lacks reftable support");
        return Ok(false);
    }
    assert!(output.status.success(), "{hash}/{backend}: {output:?}");
    git(root, &["config", "core.autocrlf", "false"])?;
    git(root, &["config", "gc.auto", "0"])?;
    Ok(true)
}

/// Commit everything staged as `author` on day `day` of January 2026.
fn commit(root: &Path, author: &str, day: u32, message: &str) -> Result {
    let date = format!("2026-01-{day:02}T00:00:00Z");
    let email = format!("{}@example.invalid", author.to_ascii_lowercase());
    let output = command(Tool::Git, root)
        .env("GIT_AUTHOR_NAME", author)
        .env("GIT_AUTHOR_EMAIL", &email)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .args(["commit", "-qm", message])
        .output()?;
    assert!(output.status.success(), "{output:?}");
    Ok(())
}

fn write_commit(root: &Path, files: &[(&str, &str)], author: &str, day: u32) -> Result {
    for (path, data) in files {
        fs::write(root.join(path), data)?;
        git(root, &["add", path])?;
    }
    commit(root, author, day, author)
}

fn same(root: &Path, args: &[&str], label: &str) -> Result {
    let expected = run(Tool::Git, root, args)?;
    let actual = run(Tool::Rgit, root, args)?;
    assert_eq!(
        actual.status.success(),
        expected.status.success(),
        "{label} {args:?}\ngit: {}\nrgit: {}",
        String::from_utf8_lossy(&expected.stderr),
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&actual.stdout),
        String::from_utf8_lossy(&expected.stdout),
        "{label} {args:?}\nrgit stderr: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    Ok(())
}

/// Drop fields that depend on the moment an uncommitted line is shown.
fn stable(output: &[u8]) -> String {
    String::from_utf8_lossy(output)
        .lines()
        .filter(|line| !line.contains("-time ") && !line.contains("-tz "))
        .map(|line| format!("{line}\n"))
        .collect()
}

/// Whitespace-only, renamed-identifier and appended-line history.
fn formatting_history(root: &Path) -> Result {
    write_commit(
        root,
        &[(
            "f.c",
            "int alpha = 1;\nint beta = 2;\nint gamma = 3;\nint delta = 4;\n",
        )],
        "Alice",
        1,
    )?;
    write_commit(
        root,
        &[(
            "f.c",
            "int alpha = 1;\nint beta = 22;\nint gamma = 3;\nint delta = 4;\nint eps = 5;\n",
        )],
        "Bob",
        2,
    )?;
    write_commit(
        root,
        &[(
            "f.c",
            "int  alpha  =  1;\nint beta = 22;\nint   gamma = 3;\nint delta=4;\nint eps = 5;\nint zeta = 6;\n",
        )],
        "Carol",
        3,
    )
}

#[test]
fn blame_formatting_and_whitespace_match_c_git() -> Result {
    for (hash, backend) in FORMATS {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        if !init(root, hash, backend)? {
            continue;
        }
        formatting_history(root)?;
        let label = format!("{hash}/{backend}");
        for flags in [
            &[][..],
            &["-w"],
            &["-w", "-b"],
            &["-w", "--root"],
            &["-w", "-e"],
            &["-w", "-f"],
            &["-w", "-n"],
            &["-w", "-l"],
            &["-w", "-l", "-b"],
            &["-w", "-t"],
            &["-w", "--abbrev=10"],
            &["-w", "--abbrev=4"],
            &["-w", "--date=short"],
            &["-w", "--date=unix"],
            &["-w", "--date=raw"],
            &["-w", "--date=rfc"],
            &["-w", "--date=default"],
            &["-w", "--date=format:%Y"],
            &["-w", "-c"],
            &["-w", "-c", "-b"],
            &["-w", "-c", "-l"],
            &["-w", "-c", "-t"],
            &["-w", "-c", "-e"],
            &["-w", "-s", "-n", "-f"],
            &["-w", "-L", "2,4"],
            &["-w", "-p"],
            &["-w", "--line-porcelain"],
            &["-w", "--root", "--porcelain"],
            &["-w", "-b", "--root"],
        ] {
            let mut args = vec!["blame"];
            args.extend_from_slice(flags);
            args.push("f.c");
            same(root, &args, &label)?;
        }
        for config in [
            "blame.showEmail=true",
            "blame.blankBoundary=true",
            "blame.showRoot=true",
            "blame.date=short",
        ] {
            same(root, &["-c", config, "blame", "-w", "f.c"], &label)?;
        }
        let incremental = |tool| -> Result<Vec<String>> {
            let output = ok(tool, root, &["blame", "-w", "--incremental", "f.c"])?;
            // Entries are unordered; compare them as sorted records.
            let text = String::from_utf8(output)?;
            let mut entries = Vec::new();
            let mut current = String::new();
            for line in text.lines() {
                current.push_str(line);
                current.push('\n');
                if line.starts_with("filename ") {
                    entries.push(std::mem::take(&mut current));
                }
            }
            assert!(current.is_empty(), "{text}");
            Ok(entries)
        };
        let (mut expected, mut actual) = (incremental(Tool::Git)?, incremental(Tool::Rgit)?);
        // Commit metadata accompanies whichever entry is reported first.
        let strip = |entries: &mut Vec<String>| {
            for entry in entries.iter_mut() {
                *entry = entry
                    .lines()
                    .filter(|line| {
                        !["author", "committer", "summary", "boundary"]
                            .iter()
                            .any(|key| line.starts_with(key))
                    })
                    .map(|line| format!("{line}\n"))
                    .collect();
            }
            entries.sort();
        };
        strip(&mut expected);
        strip(&mut actual);
        assert_eq!(actual, expected, "{label} --incremental");
    }
    Ok(())
}

/// History whose newest commit rewrites, inserts and appends lines.
fn ignored_history(root: &Path) -> Result<String> {
    let original = (1..=8)
        .map(|i| format!("line number {i} original\n"))
        .collect::<String>();
    write_commit(root, &[("f", &original)], "One", 1)?;
    let second = original
        .replace("line number 2 original", "line number 2 second")
        .replace("line number 6 original", "line number 6 second");
    write_commit(root, &[("f", &second)], "Two", 2)?;
    write_commit(
        root,
        &[(
            "f",
            "NEW TOP\nline number 1 original\nline number 2 second!\nINSERTED middle\nline number 3 original\nCOMPLETELY different text here\nline number 5 original\nline number 6 second!\nline number 7 original\nextra a\nextra b\nline number 8 original\nTAIL\n",
        )],
        "Three",
        3,
    )?;
    Ok(String::from_utf8(git(root, &["rev-parse", "HEAD"])?)?
        .trim()
        .to_owned())
}

// upstream=t8013
#[test]
fn blame_ignored_revisions_match_c_git() -> Result {
    for (hash, backend) in FORMATS {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        if !init(root, hash, backend)? {
            continue;
        }
        let head = ignored_history(root)?;
        let label = format!("{hash}/{backend}");
        fs::write(
            root.join("revs"),
            format!("# formatting commits\n\n  {head}  # trailing comment\n"),
        )?;
        fs::write(root.join("empty"), "# nothing\n")?;
        let marks = [
            "-c",
            "blame.markIgnoredLines=true",
            "-c",
            "blame.markUnblamableLines=true",
        ];
        for args in [
            &["blame", "--ignore-rev", "HEAD", "f"][..],
            &[
                "blame",
                "--ignore-rev",
                "HEAD",
                "--ignore-rev",
                "HEAD~1",
                "f",
            ],
            &["blame", "--ignore-revs-file", "revs", "f"],
            &["blame", "--ignore-revs-file", "empty", "f"],
            &["blame", "--ignore-revs-file", "revs", "-p", "f"],
            &["blame", "--ignore-rev", "HEAD", "-c", "f"],
        ] {
            same(root, args, &label)?;
            let marked = [&marks[..], args].concat();
            same(root, &marked, &label)?;
        }
        let marked_porcelain = [
            &marks[..],
            &["blame", "--ignore-rev", "HEAD", "--line-porcelain", "f"],
        ]
        .concat();
        same(root, &marked_porcelain, &label)?;
        // Configured lists apply unless an empty name resets them.
        git(root, &["config", "blame.ignoreRevsFile", "revs"])?;
        same(root, &["blame", "-s", "f"], &label)?;
        same(
            root,
            &["blame", "-s", "--ignore-revs-file", "", "f"],
            &label,
        )?;
        same(
            root,
            &[
                "blame",
                "-s",
                "--ignore-revs-file",
                "",
                "--ignore-revs-file",
                "revs",
                "f",
            ],
            &label,
        )?;
        git(root, &["config", "--unset", "blame.ignoreRevsFile"])?;
        // Abbreviated names, missing files and non-commits are refused.
        fs::write(root.join("short"), format!("{}\n", &head[..10]))?;
        let tree = String::from_utf8(git(root, &["rev-parse", "HEAD^{tree}"])?)?;
        for args in [
            &["blame", "--ignore-revs-file", "short", "f"][..],
            &["blame", "--ignore-revs-file", "missing", "f"],
            &["blame", "--ignore-rev", "no-such-revision", "f"],
            &["blame", "--ignore-rev", tree.trim(), "f"],
        ] {
            let expected = run(Tool::Git, root, args)?;
            let actual = run(Tool::Rgit, root, args)?;
            assert!(!expected.status.success(), "{label} {args:?}");
            assert_eq!(
                actual.status.code(),
                Some(128),
                "{label} {args:?}: {actual:?}"
            );
            assert!(actual.stdout.is_empty(), "{label} {args:?}");
        }
    }
    Ok(())
}

#[test]
fn blame_moves_and_copies_match_c_git() -> Result {
    for (hash, backend) in FORMATS {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        if !init(root, hash, backend)? {
            continue;
        }
        let label = format!("{hash}/{backend}");
        let alpha = "function first_block_alpha() {\n  return compute_alpha_value();\n}\n";
        let beta = "function second_block_beta() {\n  return compute_beta_value();\n}\n";
        let helpers = "helper_two_long_line_of_code();\nhelper_three_long_line_code();\n";
        write_commit(
            root,
            &[
                ("a.js", &format!("{alpha}{beta}")),
                (
                    "lib.js",
                    &format!("helper_one_long_line_of_code();\n{helpers}"),
                ),
                (
                    "stable.js",
                    "stable_unchanged_source_line_with_many_words();\nsecond_stable_line_with_more_identifiers();\n",
                ),
            ],
            "One",
            1,
        )?;
        write_commit(root, &[("a.js", &format!("{beta}{alpha}"))], "Two", 2)?;
        write_commit(
            root,
            &[
                ("a.js", &format!("{beta}{helpers}{alpha}")),
                ("lib.js", "helper_one_long_line_of_code();\n"),
            ],
            "Three",
            3,
        )?;
        // A new file copies lines from a file the commit leaves untouched.
        write_commit(
            root,
            &[(
                "new.js",
                "stable_unchanged_source_line_with_many_words();\nsecond_stable_line_with_more_identifiers();\nfresh();\n",
            )],
            "Four",
            4,
        )?;
        // Without detection, swapping two equal-length blocks has two
        // minimal alignments; rgit and C Git may keep different halves.
        for path in ["a.js", "new.js"] {
            assert_eq!(
                rgit(root, &["blame", "-s", "-M100", path])?,
                rgit(root, &["blame", "-s", path])?,
                "{label} -M100 {path}"
            );
        }
        for flags in [
            &["-M"][..],
            &["-M5"],
            &["-C"],
            &["-C5"],
            &["-C", "-C"],
            &["-C", "-C", "-C"],
            &["-w", "-M"],
            &["-C", "-p"],
            &["-C", "-n"],
        ] {
            for path in ["a.js", "new.js"] {
                let mut args = vec!["blame", "-s"];
                args.extend_from_slice(flags);
                args.push(path);
                same(root, &args, &label)?;
            }
        }
    }
    Ok(())
}

#[test]
fn blame_contents_matches_c_git() -> Result {
    for (hash, backend) in FORMATS {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        if !init(root, hash, backend)? {
            continue;
        }
        formatting_history(root)?;
        let label = format!("{hash}/{backend}");
        fs::create_dir(root.join("sub"))?;
        fs::write(
            root.join("sub/c.txt"),
            "int beta = 22;\nnew stuff\nint eps = 5;\n",
        )?;
        for args in [
            &["blame", "-s", "--contents", "sub/c.txt", "f.c"][..],
            &["blame", "-s", "--contents", "sub/c.txt", "HEAD~1", "f.c"],
            &["blame", "-s", "-w", "--contents", "sub/c.txt", "f.c"],
            &["blame", "-s", "-M", "--contents", "sub/c.txt", "f.c"],
        ] {
            same(root, args, &label)?;
            let porcelain = [args, &["--porcelain"]].concat();
            let expected = ok(Tool::Git, root, &porcelain)?;
            let actual = ok(Tool::Rgit, root, &porcelain)?;
            assert_eq!(stable(&actual), stable(&expected), "{label} {porcelain:?}");
        }
        let input = b"int beta = 22;\nfrom stdin\n";
        let args = ["blame", "--line-porcelain", "--contents", "-", "f.c"];
        let expected = run_with(Tool::Git, root, &args, input)?;
        let actual = run_with(Tool::Rgit, root, &args, input)?;
        assert!(
            expected.status.success() && actual.status.success(),
            "{actual:?}"
        );
        assert_eq!(
            stable(&actual.stdout),
            stable(&expected.stdout),
            "{label} stdin"
        );
        // A path missing from the starting revision is refused.
        let missing = run(
            Tool::Rgit,
            root,
            &["blame", "--contents", "sub/c.txt", "nope.c"],
        )?;
        assert_eq!(missing.status.code(), Some(128), "{missing:?}");
        // The tracked worktree file uses the same synthetic revision.
        fs::write(root.join("f.c"), "int beta = 22;\nworktree line\n")?;
        let expected = ok(Tool::Git, root, &["blame", "--porcelain", "f.c"])?;
        let actual = ok(Tool::Rgit, root, &["blame", "--porcelain", "f.c"])?;
        assert_eq!(stable(&actual), stable(&expected), "{label} worktree");
    }
    Ok(())
}

/// `ours`/`theirs` branches that conflict in `tracked` and `other-file`.
fn conflicting_branches(root: &Path) -> Result {
    write_commit(
        root,
        &[("tracked", "base\n"), ("other-file", "base\n")],
        "Base",
        1,
    )?;
    git(root, &["branch", "base"])?;
    git(root, &["switch", "-qc", "other"])?;
    write_commit(
        root,
        &[("tracked", "theirs\n"), ("other-file", "theirs two\n")],
        "Theirs",
        2,
    )?;
    git(root, &["switch", "-q", "main"])?;
    write_commit(
        root,
        &[("tracked", "ours\n"), ("other-file", "ours two\n")],
        "Ours",
        3,
    )
}

fn notices(output: &Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter(|line| {
            [
                "Recorded ",
                "Resolved ",
                "Staged ",
                "Updated preimage",
                "Forgot ",
            ]
            .iter()
            .any(|prefix| line.starts_with(prefix))
        })
        .map(str::to_owned)
        .collect()
}

fn unmerged(root: &Path) -> Result<Vec<u8>> {
    git(root, &["ls-files", "-u"])
}

#[test]
fn rerere_notices_and_autoupdate_match_c_git() -> Result {
    for (hash, backend) in FORMATS {
        for (recorder, consumer) in [(Tool::Git, Tool::Rgit), (Tool::Rgit, Tool::Git)] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            if !init(root, hash, backend)? {
                continue;
            }
            let label = format!("{hash}/{backend} {recorder:?}->{consumer:?}");
            git(root, &["config", "rerere.enabled", "true"])?;
            conflicting_branches(root)?;
            let merged = run(recorder, root, &["merge", "other"])?;
            assert_eq!(merged.status.code(), Some(1), "{label}: {merged:?}");
            assert_eq!(
                notices(&merged),
                [
                    "Recorded preimage for 'other-file'",
                    "Recorded preimage for 'tracked'"
                ],
                "{label}"
            );
            fs::write(root.join("tracked"), "resolved\n")?;
            fs::write(root.join("other-file"), "resolved two\n")?;
            let recorded = run(recorder, root, &["rerere"])?;
            assert_eq!(
                notices(&recorded),
                [
                    "Recorded resolution for 'other-file'.",
                    "Recorded resolution for 'tracked'."
                ],
                "{label}"
            );
            ok(recorder, root, &["merge", "--abort"])?;

            // Configuration stages, and the command-line choice overrides it.
            git(root, &["config", "rerere.autoUpdate", "true"])?;
            let staged = run(consumer, root, &["merge", "other"])?;
            assert_eq!(staged.status.code(), Some(1), "{label}: {staged:?}");
            assert_eq!(
                notices(&staged),
                [
                    "Staged 'other-file' using previous resolution.",
                    "Staged 'tracked' using previous resolution."
                ],
                "{label}"
            );
            assert!(unmerged(root)?.is_empty(), "{label}");
            assert_eq!(git(root, &["show", ":tracked"])?, b"resolved\n");
            assert_eq!(git(root, &["show", ":other-file"])?, b"resolved two\n");
            ok(consumer, root, &["merge", "--abort"])?;
            let resolved = run(
                consumer,
                root,
                &["merge", "--no-rerere-autoupdate", "other"],
            )?;
            assert_eq!(
                notices(&resolved),
                [
                    "Resolved 'other-file' using previous resolution.",
                    "Resolved 'tracked' using previous resolution."
                ],
                "{label}"
            );
            assert_eq!(fs::read(root.join("tracked"))?, b"resolved\n");
            assert!(!unmerged(root)?.is_empty(), "{label}");

            // `rerere` itself honors the same choice for recreated conflicts.
            git(root, &["config", "--unset", "rerere.autoUpdate"])?;
            git(root, &["checkout", "-m", "tracked", "other-file"])?;
            let replayed = run(consumer, root, &["rerere", "--rerere-autoupdate"])?;
            assert!(replayed.status.success(), "{label}: {replayed:?}");
            assert_eq!(
                notices(&replayed),
                [
                    "Staged 'other-file' using previous resolution.",
                    "Staged 'tracked' using previous resolution."
                ],
                "{label}"
            );
            assert!(unmerged(root)?.is_empty(), "{label}");
            ok(consumer, root, &["merge", "--abort"])?;

            let conflicted = run(consumer, root, &["merge", "other"])?;
            assert_eq!(conflicted.status.code(), Some(1), "{label}");
            let forgot = run(consumer, root, &["rerere", "forget", "tracked"])?;
            assert!(forgot.status.success(), "{label}: {forgot:?}");
            assert_eq!(
                notices(&forgot),
                [
                    "Updated preimage for 'tracked'",
                    "Forgot resolution for 'tracked'"
                ],
                "{label}"
            );
            ok(consumer, root, &["merge", "--abort"])?;
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn rerere_autoupdate_stages_in_rebase_cherry_pick_and_revert() -> Result {
    for (hash, backend) in FORMATS {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        if !init(root, hash, backend)? {
            continue;
        }
        let label = format!("{hash}/{backend}");
        git(root, &["config", "rerere.enabled", "true"])?;
        conflicting_branches(root)?;
        // C Git records the merge resolution; rgit reuses it elsewhere.
        let merged = run(Tool::Git, root, &["merge", "other"])?;
        assert_eq!(merged.status.code(), Some(1));
        fs::write(root.join("tracked"), "resolved\n")?;
        fs::write(root.join("other-file"), "resolved two\n")?;
        git(root, &["add", "tracked", "other-file"])?;
        git(root, &["commit", "-qm", "resolved merge"])?;
        git(root, &["reset", "-q", "--hard", "HEAD^1"])?;
        for operation in [&["cherry-pick"][..], &["rebase"]] {
            let args = [operation, &["--rerere-autoupdate", "other"]].concat();
            let stopped = run(Tool::Rgit, root, &args)?;
            assert_eq!(
                stopped.status.code(),
                Some(1),
                "{label} {args:?}: {stopped:?}"
            );
            assert_eq!(
                notices(&stopped),
                [
                    "Staged 'other-file' using previous resolution.",
                    "Staged 'tracked' using previous resolution."
                ],
                "{label} {args:?}"
            );
            assert!(unmerged(root)?.is_empty(), "{label} {args:?}");
            assert_eq!(git(root, &["show", ":tracked"])?, b"resolved\n");
            rgit(root, &[operation[0], "--abort"])?;
        }
        // Concluding a stopped merge with `commit` records the resolution.
        git(root, &["rerere", "forget", "tracked"]).ok();
        fs::remove_dir_all(root.join(".git/rr-cache"))?;
        let merged = run(Tool::Rgit, root, &["merge", "other"])?;
        assert_eq!(merged.status.code(), Some(1), "{label}: {merged:?}");
        fs::write(root.join("tracked"), "committed\n")?;
        fs::write(root.join("other-file"), "committed two\n")?;
        rgit(root, &["add", "tracked", "other-file"])?;
        let committed = run(Tool::Rgit, root, &["commit", "-m", "merged"])?;
        assert!(committed.status.success(), "{label}: {committed:?}");
        assert_eq!(
            notices(&committed),
            [
                "Recorded resolution for 'other-file'.",
                "Recorded resolution for 'tracked'."
            ],
            "{label}"
        );
        git(root, &["reset", "-q", "--hard", "HEAD^1"])?;
        let replay = run(Tool::Git, root, &["merge", "other"])?;
        assert_eq!(replay.status.code(), Some(1));
        assert_eq!(fs::read(root.join("tracked"))?, b"committed\n");
        git(root, &["merge", "--abort"])?;
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn rerere_autoupdate_recovers_after_interruption() -> Result {
    use lifecycle_support::crash::{expect_abort, expect_injected};

    // Replaying a recorded resolution writes only the worktree file before
    // staging; there is no cache image or tracking change to interrupt.
    for (point, mode) in [
        ("rerere.before-worktree", "error"),
        ("rerere.before-worktree", "abort"),
    ] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root, "sha1", "files")?;
        git(root, &["config", "rerere.enabled", "true"])?;
        conflicting_branches(root)?;
        let merged = run(Tool::Rgit, root, &["merge", "other"])?;
        assert_eq!(merged.status.code(), Some(1));
        fs::write(root.join("tracked"), "resolved\n")?;
        fs::write(root.join("other-file"), "resolved two\n")?;
        git(root, &["rerere"])?;
        git(root, &["checkout", "-m", "tracked", "other-file"])?;
        let index = fs::read(root.join(".git/index"))?;
        let tracking = fs::read(root.join(".git/MERGE_RR"))?;
        let failed = command(Tool::Rgit, root)
            .args(["rerere", "--rerere-autoupdate"])
            .env("RGIT_FAILPOINT", format!("{point}:{mode}"))
            .output()?;
        if mode == "abort" {
            expect_abort(&failed, point)?;
        } else {
            expect_injected(&failed, point)?;
        }
        // Staging follows publication, so the index still has every stage.
        assert_eq!(fs::read(root.join(".git/index"))?, index, "{point}:{mode}");
        assert_eq!(
            fs::read(root.join(".git/MERGE_RR"))?,
            tracking,
            "{point}:{mode}"
        );
        assert_eq!(unmerged(root)?.split(|&b| b == b'\n').count(), 7);
        if mode == "abort" {
            // The interrupted process can no longer own its locks.
            for lock in [".git/MERGE_RR.lock", ".git/rr-cache.lock"] {
                fs::remove_file(root.join(lock))?;
            }
        }
        git(root, &["checkout", "-m", "tracked", "other-file"])?;
        let retried = run(Tool::Rgit, root, &["rerere", "--rerere-autoupdate"])?;
        assert!(retried.status.success(), "{point}:{mode}: {retried:?}");
        assert!(unmerged(root)?.is_empty(), "{point}:{mode}");
        assert_eq!(git(root, &["show", ":tracked"])?, b"resolved\n");
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_rerere_autoupdate_stages_live_and_final_unmapped_resolution() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for (hash, backend) in FORMATS {
        for phase in ["live", "final-unmap"] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            if !init(root, hash, backend)? {
                continue;
            }
            git(root, &["config", "rerere.enabled", "true"])?;
            write_commit(root, &[("mapped", "base\n")], "Base", 1)?;
            git(root, &["switch", "-qc", "other"])?;
            write_commit(root, &[("mapped", "theirs\n")], "Theirs", 2)?;
            git(root, &["switch", "-q", "main"])?;
            write_commit(root, &[("mapped", "ours\n")], "Ours", 3)?;
            let merged = run(Tool::Rgit, root, &["merge", "other"])?;
            assert_eq!(merged.status.code(), Some(1));
            // The helper flips every mapped byte, which removes the markers.
            let expected = fs::read(root.join("mapped"))?
                .into_iter()
                .map(|b| b ^ 1)
                .collect::<Vec<_>>();
            let rgit = env!("CARGO_BIN_EXE_rgit");
            let mut gate = Command::new("python3");
            gate.arg(&helper)
                .arg(root)
                .arg(phase)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.invalid");
            for args in [
                &["rerere"][..],
                &["merge", "--abort"],
                &["-c", "rerere.autoUpdate=true", "merge", "other"],
            ] {
                gate.arg("::command::")
                    .arg(rgit)
                    .arg("-C")
                    .arg(root)
                    .args(args);
            }
            let result = gate.output()?;
            assert!(result.status.success(), "{result:?}");
            let output = std::str::from_utf8(&result.stdout)?;
            if output.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                eprintln!("{output}");
                continue;
            }
            assert!(output.contains("STATUS PASS APFS"), "{output}");
            let codes = output
                .lines()
                .filter_map(|line| line.strip_prefix("RESULT "))
                .map(|line| line.split(' ').next().unwrap_or_default().to_owned())
                .collect::<Vec<_>>();
            assert_eq!(codes, ["0", "0", "1"], "{output}");
            assert!(
                unmerged(root)?.is_empty(),
                "{hash}/{backend}/{phase}: {output}"
            );
            assert_eq!(git(root, &["show", ":mapped"])?, expected);
            assert_eq!(fs::read(root.join("mapped"))?, expected);
            git(root, &["merge", "--abort"])?;
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[test]
fn native_apfs_rerere_autoupdate_stages_live_and_final_unmapped_resolution() {
    eprintln!("SKIP native APFS rerere auto-staging requires macOS");
}
