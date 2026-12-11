//! Read-only differential parity between rgit and C Git on realistic
//! repositories.
//!
//! Fixture mode always runs: C Git builds a SHA-1 repository with packed
//! history, nested and non-ASCII paths, branches, tags, a stash, a submodule
//! and a dirty worktree, once with files refs and once with reftable. Both
//! implementations then run the same read-only commands, and their stdout and
//! exit status must match byte for byte.
//!
//! Real-repository mode runs the same commands against an existing checkout
//! named by `RGIT_PARITY_REPO`; without it the test only prints a skip note.
//! `RGIT_PARITY_BIN` can name another rgit binary, such as a release build.
//! Both tools run with `GIT_OPTIONAL_LOCKS=0`, and nothing in the command list
//! writes to the repository.
//!
//! C Git is used only as a fixture generator and as the comparison
//! implementation.

#[allow(unused_imports)]
use crate::support;

use std::{
    ffi::OsString,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use support::Result;
use tempfile::TempDir;

/// How two stdouts are compared.
#[derive(Clone, Copy)]
enum Compare {
    /// Byte for byte.
    Bytes,
    /// The same multiset of lines, in any order. Only for output whose
    /// order C Git does not define.
    SortedLines,
}

/// One command compared on every repository.
struct Case {
    args: &'static [&'static str],
    /// A revision that must resolve to a commit before the command applies.
    needs: Option<&'static str>,
    compare: Compare,
    /// A divergence recorded in docs/compatibility.md. The mismatch is still computed
    /// and printed in full, but does not fail the test; in fixture mode a
    /// known diff that no longer reproduces fails as stale.
    known_diff: Option<&'static str>,
}

const fn case(args: &'static [&'static str], needs: Option<&'static str>) -> Case {
    Case {
        args,
        needs,
        compare: Compare::Bytes,
        known_diff: None,
    }
}

const CASES: &[Case] = &[
    case(&["status", "--porcelain=v1"], None),
    case(&["status", "--porcelain=v2"], None),
    case(&["status", "--porcelain=v2", "--branch"], None),
    case(&["ls-files", "--stage"], None),
    case(&["ls-tree", "-r", "HEAD"], Some("HEAD")),
    case(&["for-each-ref"], None),
    case(&["rev-list", "--count", "HEAD"], Some("HEAD")),
    case(&["log", "-n", "20", "--oneline"], Some("HEAD")),
    Case {
        // KNOWN DIFF: rgit refuses two-dot (and three-dot) operands to
        // `diff` with exit 128 "unsupported repository capability: revision
        // syntax"; C Git compares the two endpoints. Recorded under "Known
        // diff differences" in docs/compatibility.md.
        known_diff: Some("`diff A..B` range operand refused"),
        ..case(&["diff", "--stat", "HEAD~5..HEAD"], Some("HEAD~5"))
    },
    // The same comparison spelled as two operands, so the statistics are
    // still compared while the range spelling is refused.
    Case {
        // KNOWN DIFF: (1) rgit `diff` does not detect renames by default
        // (C Git's `diff.renames` defaults to true; `rgit diff -M` matches);
        // (2) rgit neither abbreviates long names with `.../` nor scales the
        // `--stat` graph to C Git's 80-column budget. Recorded under "Known
        // diff differences" in docs/compatibility.md.
        known_diff: Some("default rename detection; --stat name and graph width"),
        ..case(&["diff", "--stat", "HEAD~5", "HEAD"], Some("HEAD~5"))
    },
    Case {
        // C Git reports dangling objects in an unspecified internal order;
        // rgit sorts them by object ID. docs/compatibility.md records that
        // fsck diagnostics differ, so compare the reported set, not order.
        compare: Compare::SortedLines,
        ..case(&["fsck", "--connectivity-only"], None)
    },
];

/// Isolated configuration, home and identity shared by both implementations.
struct Isolation {
    dir: TempDir,
}

impl Isolation {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        fs::create_dir_all(dir.path().join("home"))?;
        fs::create_dir_all(dir.path().join("xdg"))?;
        Ok(Self { dir })
    }

    fn apply<'a>(&self, command: &'a mut Command) -> &'a mut Command {
        let root = self.dir.path();
        command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env("HOME", root.join("home"))
            .env("XDG_CONFIG_HOME", root.join("xdg"))
            .env("GIT_AUTHOR_NAME", "Parity Author")
            .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
            .env("GIT_COMMITTER_NAME", "Parity Committer")
            .env("GIT_COMMITTER_EMAIL", "committer@example.invalid")
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            .env("TZ", "UTC")
            .env("LC_ALL", "C")
            .env("LANG", "C")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_NAMESPACE")
            .env_remove("GIT_CEILING_DIRECTORIES")
            .env_remove("GIT_EXTERNAL_DIFF")
            .env_remove("GIT_PAGER")
            .env_remove("PAGER")
    }

    /// C Git used to build fixtures (writes allowed).
    fn git_build(&self, root: &Path, args: &[&str]) -> Result<Output> {
        let mut command = Command::new("git");
        self.apply(&mut command).current_dir(root).args(args);
        let output = command.output()?;
        assert!(
            output.status.success(),
            "fixture git {args:?} in {}: {}",
            root.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output)
    }

    /// C Git for a fixture commit at a distinct, increasing timestamp.
    fn git_at(&self, root: &Path, when: u32, args: &[&str]) -> Result<Output> {
        // Git's raw date format: seconds since the epoch and a UTC offset.
        let date = format!("{} +0000", 1_767_225_600 + u64::from(when) * 60);
        let mut command = Command::new("git");
        self.apply(&mut command)
            .current_dir(root)
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .args(args);
        let output = command.output()?;
        assert!(
            output.status.success(),
            "fixture git {args:?} in {}: {}",
            root.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output)
    }

    /// One read-only run, never allowed to take optional locks.
    fn read_only(&self, program: &OsString, root: &Path, args: &[&str]) -> Result<Output> {
        let mut command = Command::new(program);
        self.apply(&mut command)
            .current_dir(root)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .arg("-C")
            .arg(root)
            .args(args);
        Ok(command.output()?)
    }
}

fn rgit_program() -> OsString {
    std::env::var_os("RGIT_PARITY_BIN")
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| OsString::from(env!("CARGO_BIN_EXE_rgit")))
}

fn write(root: &Path, path: &str, bytes: &[u8]) -> Result {
    let path = root.join(path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, bytes)?;
    Ok(())
}

#[cfg(unix)]
fn make_executable(root: &Path, path: &str) -> Result {
    use std::os::unix::fs::PermissionsExt;
    let path = root.join(path);
    let mut permissions = fs::metadata(&path)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions)?;
    Ok(())
}

#[cfg(not(unix))]
fn make_executable(_root: &Path, _path: &str) -> Result {
    Ok(())
}

fn lines(count: usize, label: &str) -> Vec<u8> {
    (0..count)
        .map(|line| format!("{label} line {line}\n"))
        .collect::<String>()
        .into_bytes()
}

/// A small upstream repository used as the submodule.
fn build_submodule_origin(iso: &Isolation, root: &Path, ref_format: &str) -> Result {
    fs::create_dir_all(root)?;
    iso.git_build(
        root,
        &[
            "init",
            "-q",
            "-b",
            "main",
            "--object-format=sha1",
            &format!("--ref-format={ref_format}"),
        ],
    )?;
    write(root, "README", b"vendored library\n")?;
    write(root, "src/vendor.c", &lines(12, "vendor"))?;
    iso.git_at(root, 1, &["add", "-A"])?;
    iso.git_at(root, 1, &["commit", "-q", "-m", "vendor: initial import"])?;
    write(root, "src/vendor.c", &lines(15, "vendor"))?;
    iso.git_at(root, 2, &["commit", "-q", "-am", "vendor: extend"])?;
    Ok(())
}

/// Build the realistic superproject. The returned directory holds the
/// superproject at `repo/` and the submodule origin at `vendor-origin/`.
fn build_fixture(iso: &Isolation, ref_format: &str) -> Result<(TempDir, PathBuf)> {
    let base = tempfile::tempdir()?;
    let origin = base.path().join("vendor-origin");
    build_submodule_origin(iso, &origin, ref_format)?;

    let repo = base.path().join("repo");
    fs::create_dir_all(&repo)?;
    let r = repo.as_path();
    iso.git_build(
        r,
        &[
            "init",
            "-q",
            "-b",
            "main",
            "--object-format=sha1",
            &format!("--ref-format={ref_format}"),
        ],
    )?;

    // 1: initial layout.
    write(r, "README.md", b"# Parity fixture\n\nA realistic layout.\n")?;
    write(r, ".gitignore", b"*.log\nbuild/\n")?;
    write(r, "src/main.rs", &lines(30, "main"))?;
    write(r, "src/core/lib.rs", &lines(40, "lib"))?;
    write(r, "src/core/util.rs", &lines(25, "util"))?;
    write(r, "docs/guides/intro.md", b"Intro\n=====\n\nWelcome.\n")?;
    write(r, "scripts/build.sh", b"#!/bin/sh\necho build\n")?;
    write(r, "scripts/deploy.sh", b"#!/bin/sh\necho deploy\n")?;
    iso.git_at(r, 10, &["add", "-A"])?;
    iso.git_at(r, 10, &["commit", "-q", "-m", "Initial layout"])?;
    iso.git_build(r, &["tag", "v0.1"])?;

    // 2: deep nesting with spaces.
    write(
        r,
        "src/core/deep nested/level4/file with spaces.txt",
        b"spaces in every component\n",
    )?;
    write(
        r,
        "src/core/deep nested/level4/level5/leaf.rs",
        &lines(8, "leaf"),
    )?;
    iso.git_at(r, 11, &["add", "-A"])?;
    iso.git_at(r, 11, &["commit", "-q", "-m", "Add deeply nested modules"])?;

    // 3: UTF-8 names and an edit.
    write(r, "docs/guides/día uno/notas.md", "Día uno\n".as_bytes())?;
    write(r, "ünïcödé.txt", "ünïcödé\n".as_bytes())?;
    write(r, "src/main.rs", &lines(34, "main"))?;
    iso.git_at(r, 12, &["add", "-A"])?;
    iso.git_at(
        r,
        12,
        &["commit", "-q", "-m", "Add UTF-8 docs and extend main"],
    )?;

    // Feature branch with two commits, merged later.
    iso.git_build(r, &["switch", "-q", "-c", "feature/topic"])?;
    write(r, "src/feature/mod.rs", &lines(20, "feature"))?;
    iso.git_at(r, 13, &["add", "-A"])?;
    iso.git_at(r, 13, &["commit", "-q", "-m", "feature: scaffold"])?;
    write(r, "src/feature/mod.rs", &lines(26, "feature"))?;
    iso.git_at(r, 14, &["commit", "-q", "-am", "feature: finish"])?;
    iso.git_build(r, &["switch", "-q", "main"])?;

    // 4: binary asset and executable bit.
    let mut binary = vec![0_u8, 1, 2, 3, 0xff, 0xfe];
    binary.extend((0..=255_u8).cycle().take(2048));
    write(r, "assets/logo.bin", &binary)?;
    make_executable(r, "scripts/build.sh")?;
    iso.git_at(r, 15, &["add", "-A"])?;
    iso.git_at(
        r,
        15,
        &["commit", "-q", "-m", "Add logo; make build executable"],
    )?;

    // 5: rename and delete.
    iso.git_build(r, &["mv", "src/core/util.rs", "src/core/helpers.rs"])?;
    iso.git_build(r, &["rm", "-q", "docs/guides/intro.md"])?;
    iso.git_at(r, 16, &["commit", "-q", "-m", "Rename util; drop intro"])?;

    // 6: submodule.
    let origin_url = origin.to_str().ok_or("non-UTF-8 temp path")?;
    iso.git_at(
        r,
        17,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            origin_url,
            "libs/vendor",
        ],
    )?;
    iso.git_at(r, 17, &["commit", "-q", "-m", "Add vendor submodule"])?;

    // 7: merge the feature branch.
    iso.git_at(
        r,
        18,
        &[
            "merge",
            "-q",
            "--no-ff",
            "-m",
            "Merge branch 'feature/topic'",
            "feature/topic",
        ],
    )?;
    iso.git_build(r, &["tag", "-a", "v1.0", "-m", "Release 1.0"])?;

    // 8-9: more history on main, including binary and mode-only changes.
    binary.extend(b"v2");
    write(r, "assets/logo.bin", &binary)?;
    write(r, "src/core/lib.rs", &lines(44, "lib"))?;
    write(r, "CHANGELOG.md", b"## 1.0\n- first release\n")?;
    // A long path with many changed lines, so the `--stat` graph must be
    // scaled to fit 80 columns, as in real repositories.
    write(
        r,
        "docs/architecture/decisions/0001-record-a-rather-long-decision-name.md",
        &lines(120, "decision"),
    )?;
    iso.git_at(r, 19, &["add", "-A"])?;
    iso.git_at(r, 19, &["commit", "-q", "-m", "Update lib and changelog"])?;
    write(r, "src/main.rs", &lines(36, "main"))?;
    make_executable(r, "scripts/deploy.sh")?;
    iso.git_at(
        r,
        20,
        &["commit", "-q", "-am", "Tweak main; make deploy executable"],
    )?;

    // Diverged release branch with an annotated tag.
    iso.git_build(r, &["branch", "release/1.x", "v1.0"])?;
    iso.git_build(r, &["switch", "-q", "release/1.x"])?;
    write(r, "CHANGELOG.md", b"## 1.0.1\n- hotfix\n")?;
    iso.git_at(r, 21, &["add", "-A"])?;
    iso.git_at(r, 21, &["commit", "-q", "-m", "Hotfix 1.0.1"])?;
    iso.git_at(r, 21, &["tag", "-a", "v1.0.1", "-m", "Hotfix release"])?;
    iso.git_build(r, &["switch", "-q", "main"])?;
    iso.git_build(r, &["branch", "experimental", "HEAD~1"])?;
    iso.git_build(r, &["update-ref", "refs/remotes/origin/main", "HEAD~2"])?;
    iso.git_build(
        r,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    )?;

    // A stash entry.
    write(r, "src/core/lib.rs", &lines(45, "lib"))?;
    iso.git_at(r, 22, &["stash", "push", "-q", "-m", "wip: lib experiment"])?;

    // Dirty worktree: staged, unstaged, deleted, untracked and ignored
    // entries, plus modified content inside the submodule.
    write(r, "src/new_module.rs", &lines(5, "new"))?;
    write(r, "README.md", b"# Parity fixture\n\nStaged edit.\n")?;
    iso.git_build(r, &["add", "src/new_module.rs", "README.md"])?;
    write(
        r,
        "README.md",
        b"# Parity fixture\n\nStaged edit.\nUnstaged too.\n",
    )?;
    write(r, "src/main.rs", &lines(37, "main"))?;
    fs::remove_file(r.join("CHANGELOG.md"))?;
    write(r, "scratch notes.txt", b"untracked\n")?;
    write(r, "tmp output/a.txt", b"untracked dir\n")?;
    write(r, "tmp output/nested/b.txt", b"nested untracked\n")?;
    write(r, "debug.log", b"ignored\n")?;
    write(r, "build/out.o", b"ignored dir\n")?;
    write(r, "libs/vendor/src/vendor.c", &lines(16, "vendor"))?;

    // Pack everything reachable (including the index) and pack the refs.
    iso.git_build(r, &["repack", "-adq"])?;
    iso.git_build(r, &["pack-refs", "--all"])?;

    Ok((base, repo))
}

fn clip(bytes: &[u8]) -> String {
    const LIMIT: usize = 16 * 1024;
    let text = String::from_utf8_lossy(bytes);
    if text.len() <= LIMIT {
        return text.into_owned();
    }
    let mut end = LIMIT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n... [{} more bytes clipped]",
        &text[..end],
        text.len() - end
    )
}

/// Lines present on only one side, in order, to localize the divergence
/// without a diff dependency.
fn line_diff(expected: &[u8], actual: &[u8]) -> String {
    let expected: Vec<&[u8]> = expected.split(|byte| *byte == b'\n').collect();
    let actual: Vec<&[u8]> = actual.split(|byte| *byte == b'\n').collect();
    let first = expected
        .iter()
        .zip(&actual)
        .position(|(left, right)| left != right)
        .unwrap_or(expected.len().min(actual.len()));
    let mut out = format!(
        "first differing line: {} (git {} lines, rgit {} lines)\n",
        first + 1,
        expected.len(),
        actual.len()
    );
    let only = |side: &[&[u8]], other: &[&[u8]]| {
        let other: std::collections::BTreeSet<&[u8]> = other.iter().copied().collect();
        side.iter()
            .filter(|line| !other.contains(*line))
            .take(40)
            .map(|line| String::from_utf8_lossy(line).into_owned())
            .collect::<Vec<_>>()
    };
    for line in only(&expected, &actual) {
        let _ = writeln!(out, "- git:  {line}");
    }
    for line in only(&actual, &expected) {
        let _ = writeln!(out, "+ rgit: {line}");
    }
    out
}

fn sorted_lines(bytes: &[u8]) -> Vec<&[u8]> {
    let mut lines: Vec<&[u8]> = bytes.split(|byte| *byte == b'\n').collect();
    lines.sort_unstable();
    lines
}

/// Run one case with both tools. Returns a full report when they differ.
fn compare(
    iso: &Isolation,
    label: &str,
    repo: &Path,
    rgit: &OsString,
    case: &Case,
) -> Result<Option<String>> {
    let args = case.args;
    let expected = iso.read_only(&OsString::from("git"), repo, args)?;
    let actual = iso.read_only(rgit, repo, args)?;
    let same_status = expected.status.code() == actual.status.code();
    let same_stdout = match case.compare {
        Compare::Bytes => expected.stdout == actual.stdout,
        Compare::SortedLines => sorted_lines(&expected.stdout) == sorted_lines(&actual.stdout),
    };
    if same_status && same_stdout {
        return Ok(None);
    }
    Ok(Some(format!(
        "=== [{label}] `{}` in {}\n\
         exit: git {:?}, rgit {:?}\n\
         --- diff (stdout) ---\n{}\
         --- git stdout ---\n{}\n\
         --- rgit stdout ---\n{}\n\
         --- git stderr ---\n{}\n\
         --- rgit stderr ---\n{}\n",
        args.join(" "),
        repo.display(),
        expected.status.code(),
        actual.status.code(),
        line_diff(&expected.stdout, &actual.stdout),
        clip(&expected.stdout),
        clip(&actual.stdout),
        clip(&expected.stderr),
        clip(&actual.stderr),
    )))
}

/// Whether C Git resolves `revision` to a commit in `repo`.
fn resolves(iso: &Isolation, repo: &Path, revision: &str) -> Result<bool> {
    let spec = format!("{revision}^{{commit}}");
    let output = iso.read_only(
        &OsString::from("git"),
        repo,
        &["rev-parse", "--verify", "-q", &spec],
    )?;
    Ok(output.status.success())
}

#[derive(Default)]
struct Outcome {
    /// Full reports for unexpected divergences.
    mismatches: Vec<String>,
    /// Recorded known diffs that matched C Git this time.
    stale_known_diffs: Vec<String>,
}

/// Run every applicable case. Inapplicable cases and known diffs are printed
/// with their reason, never dropped silently.
fn run_cases(iso: &Isolation, label: &str, repo: &Path, rgit: &OsString) -> Result<Outcome> {
    let mut outcome = Outcome::default();
    for case in CASES {
        let command = case.args.join(" ");
        if let Some(revision) = case.needs
            && !resolves(iso, repo, revision)?
        {
            println!(
                "[{label}] SKIP  {command}: C Git cannot resolve `{revision}` to a commit \
                 (unborn branch, short or shallow history)"
            );
            continue;
        }
        match (compare(iso, label, repo, rgit, case)?, case.known_diff) {
            (None, None) => println!("[{label}] ok    {command}"),
            (None, Some(reason)) => {
                println!("[{label}] STALE {command}: known diff no longer reproduces ({reason})");
                outcome
                    .stale_known_diffs
                    .push(format!("[{label}] `{command}`: {reason}"));
            }
            (Some(report), None) => {
                println!("[{label}] DIFF  {command}");
                outcome.mismatches.push(report);
            }
            (Some(report), Some(reason)) => {
                println!("[{label}] KNOWN {command}: {reason}\n{report}");
            }
        }
    }
    Ok(outcome)
}

fn assert_no_mismatches(outcome: &Outcome) {
    if outcome.mismatches.is_empty() {
        return;
    }
    let mut message = format!(
        "{} command(s) differ between rgit and C Git:\n",
        outcome.mismatches.len()
    );
    for report in &outcome.mismatches {
        message.push_str(report);
    }
    panic!("{message}");
}

/// The fixture must actually exercise the shapes it claims to, so that a
/// passing comparison is not vacuous.
fn assert_fixture_shape(iso: &Isolation, repo: &Path) -> Result {
    let git = OsString::from("git");
    let status = iso.read_only(&git, repo, &["status", "--porcelain=v1"])?;
    let status = String::from_utf8(status.stdout)?;
    for needle in [
        "MM README.md",
        "A  src/new_module.rs",
        " M src/main.rs",
        " D CHANGELOG.md",
        " M libs/vendor",
        "?? \"scratch notes.txt\"",
        "?? \"tmp output/\"",
    ] {
        assert!(
            status.lines().any(|line| line == needle),
            "fixture status lacks {needle:?}:\n{status}"
        );
    }
    let count = iso.read_only(&git, repo, &["rev-list", "--count", "HEAD"])?;
    let count: u32 = String::from_utf8(count.stdout)?.trim().parse()?;
    assert!(count >= 8, "fixture has only {count} commits");
    let objects = iso.read_only(&git, repo, &["count-objects", "-v"])?;
    let objects = String::from_utf8(objects.stdout)?;
    assert!(
        objects.lines().any(|line| line == "count: 0"),
        "fixture still has loose objects:\n{objects}"
    );
    assert!(
        objects
            .lines()
            .any(|line| line.starts_with("packs: ") && line != "packs: 0"),
        "fixture has no pack:\n{objects}"
    );
    Ok(())
}

fn fixture_parity(ref_format: &str) -> Result {
    let iso = Isolation::new()?;
    let (_base, repo) = build_fixture(&iso, ref_format)?;
    assert_fixture_shape(&iso, &repo)?;
    let label = format!("sha1/{ref_format}");
    let outcome = run_cases(&iso, &label, &repo, &rgit_program())?;
    assert_no_mismatches(&outcome);
    // The fixture is fixed, so a known diff that stops reproducing means
    // rgit was fixed: remove its `known_diff` entry to keep it enforced.
    assert!(
        outcome.stale_known_diffs.is_empty(),
        "stale KNOWN DIFF entries now match C Git: {:#?}",
        outcome.stale_known_diffs
    );
    Ok(())
}

#[test]
fn fixture_sha1_files_matches_git() -> Result {
    fixture_parity("files")
}

#[test]
fn fixture_sha1_reftable_matches_git() -> Result {
    fixture_parity("reftable")
}

/// Compare against an existing checkout named by `RGIT_PARITY_REPO`.
/// Read-only: both tools run with `GIT_OPTIONAL_LOCKS=0` and only the
/// read-only command list.
#[test]
fn real_repository_matches_git_when_requested() -> Result {
    let Some(repo) = std::env::var_os("RGIT_PARITY_REPO").filter(|path| !path.is_empty()) else {
        println!("skip: set RGIT_PARITY_REPO=/path/to/checkout to compare a real repository");
        return Ok(());
    };
    let repo = PathBuf::from(repo);
    assert!(
        repo.is_dir(),
        "RGIT_PARITY_REPO is not a directory: {}",
        repo.display()
    );
    let iso = Isolation::new()?;
    let rgit = rgit_program();
    println!(
        "comparing {} using rgit at {}",
        repo.display(),
        Path::new(&rgit).display()
    );
    // A real repository need not exercise every known diff, so stale
    // entries are only printed here.
    let outcome = run_cases(&iso, "real", &repo, &rgit)?;
    assert_no_mismatches(&outcome);
    Ok(())
}
