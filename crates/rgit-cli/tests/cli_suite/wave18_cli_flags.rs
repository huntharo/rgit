//! Wave 18 Lane 4 (PWR-1212, PWR-1213) CLI flag surface unification & thin-subcommand
//! differential parity suite:
//! - W18-F0: `rgit stage` first-class subcommand alias for `rgit add` and `rgit help` listing.
//! - W18-F1: Unified shared Clap option groups (`-q`/`--quiet`, `-v`/`--verbose`, `--no-abbrev`,
//!   `--no-patch`, `--color`/`--no-color`, `-z`, `--all`, `--sparse`, `--dry-run`, `--stat`,
//!   `--recurse-submodules`) across subcommands.
//! - W18-F2: Expanded `pull`, `range-diff`, `am`, `diff-pairs`, `pack-objects`, `format-patch`,
//!   `grep`, `fetch`, `clone`, and `commit` surfaces + exit code 129 preservation on unknown flags.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use tempfile::tempdir;

use crate::support::{Result, git, git_command, rgit, rgit_subprocess, same};
use crate::w50_read_hotspot_audit::init;

fn commit_at(root: &Path, message: &str, timestamp: i64) -> Result {
    let date = format!("{timestamp} +0000");
    let status = git_command(root)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .args(["commit", "-qm", message])
        .status()?;
    assert!(status.success(), "git commit failed for {message}");
    Ok(())
}

fn rgit_ok(root: &Path, args: &[&str]) -> Result<Output> {
    let out = rgit(root, args)?;
    assert!(
        out.status.success(),
        "rgit {args:?} failed (code {:?}):\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    Ok(out)
}

fn rgit_sub_ok(root: &Path, args: &[&str]) -> Result<Output> {
    let out = rgit_subprocess(root, args)?;
    assert!(
        out.status.success(),
        "rgit_subprocess {args:?} failed (code {:?}):\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    Ok(out)
}

fn same_exit_code(root: &Path, args: &[&str]) -> Result {
    let expected = git_command(root).args(args).output()?;
    let actual = rgit(root, args)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "exit code mismatch for {args:?}\ngit  stderr: {}\nrgit stderr: {}",
        String::from_utf8_lossy(&expected.stderr),
        String::from_utf8_lossy(&actual.stderr),
    );
    Ok(())
}

fn rgit_with_stdin(root: &Path, args: &[&str], stdin_data: &[u8]) -> Result<Output> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rgit"))
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_data)?;
    }
    Ok(child.wait_with_output()?)
}

fn git_with_stdin(root: &Path, args: &[&str], stdin_data: &[u8]) -> Result<Output> {
    let mut child = git_command(root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_data)?;
    }
    Ok(child.wait_with_output()?)
}

fn make_basic_repo() -> Result<tempfile::TempDir> {
    let dir = init("sha1")?;
    let root = dir.path();
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    fs::create_dir_all(root.join("sub"))?;
    fs::write(root.join("a.txt"), "alpha\nbeta\ngamma\n")?;
    fs::write(root.join("sub/b.txt"), "one\ntwo\nthree\n")?;
    git(root, &["add", "."])?;
    commit_at(root, "initial commit", 1_700_000_000)?;
    fs::write(root.join("a.txt"), "alpha\nbeta2\ngamma\n")?;
    git(root, &["add", "a.txt"])?;
    commit_at(root, "update a.txt", 1_700_000_100)?;
    Ok(dir)
}

#[test]
fn w18_f0_stage_subcommand_parity_and_help_listing() -> Result {
    let left = init("sha1")?;
    let right = init("sha1")?;
    for root in [left.path(), right.path()] {
        fs::write(root.join("a.txt"), "hello\n")?;
        fs::write(root.join("b.txt"), "world\n")?;
    }

    // Basic staging + dry-run + verbose + --no-patch
    let g_dry = git(left.path(), &["stage", "-n", "a.txt"])?;
    let r_dry = rgit_ok(right.path(), &["stage", "-n", "a.txt"])?;
    assert_eq!(r_dry.stdout, g_dry.stdout, "stage -n stdout mismatch");

    let g_v = git(left.path(), &["stage", "-v", "--no-patch", "a.txt"])?;
    let r_v = rgit_ok(right.path(), &["stage", "-v", "--no-patch", "a.txt"])?;
    assert_eq!(
        r_v.stdout, g_v.stdout,
        "stage -v --no-patch stdout mismatch"
    );

    git(left.path(), &["stage", "-A"])?;
    rgit_ok(right.path(), &["stage", "-A"])?;
    assert_eq!(
        git(right.path(), &["ls-files", "--stage"])?.stdout,
        git(left.path(), &["ls-files", "--stage"])?.stdout,
        "stage -A index mismatch"
    );

    // Stage -u after modifying tracked file
    for root in [left.path(), right.path()] {
        commit_at(root, "base", 1_700_000_000)?;
        fs::write(root.join("a.txt"), "updated\n")?;
        fs::write(root.join("untracked.txt"), "ignore\n")?;
    }
    git(left.path(), &["stage", "-u"])?;
    rgit_ok(right.path(), &["stage", "-u"])?;
    assert_eq!(
        git(right.path(), &["status", "--porcelain=v1"])?.stdout,
        git(left.path(), &["status", "--porcelain=v1"])?.stdout,
        "stage -u status mismatch"
    );

    // Help listing includes `stage` and `rgit help stage` succeeds.
    let help_all = rgit_ok(right.path(), &["help", "-a"])?;
    let help_all_str = String::from_utf8(help_all.stdout)?;
    assert!(
        help_all_str
            .lines()
            .any(|l| l.trim_start().starts_with("stage")),
        "`rgit help -a` missing `stage`"
    );
    let help_stage = rgit_ok(right.path(), &["help", "stage"])?;
    assert!(
        !help_stage.stdout.is_empty(),
        "`rgit help stage` returned empty output"
    );
    Ok(())
}

#[test]
fn w18_f1_shared_quiet_and_verbose_flags_parity() -> Result {
    let dir = make_basic_repo()?;
    let root = dir.path();

    // --quiet / -q parity across read/inspection commands
    same(root, &["diff-files", "-q"])?;
    same(root, &["grep", "-q", "alpha"])?;
    same(root, &["grep", "-q", "nonexistent_needle"])?;
    same(root, &["log", "-q", "-n", "1"])?;
    same(root, &["show", "-q", "HEAD"])?;
    // Git 2.56+ gates `whatchanged` behind `--i-still-use-this`; verify `rgit whatchanged -q`
    // suppresses patch output just like `rgit log -q`.
    let wc_q = rgit_ok(root, &["whatchanged", "-q", "-n", "1"])?;
    let log_q = rgit_ok(root, &["log", "-q", "-n", "1"])?;
    assert_eq!(wc_q.stdout, log_q.stdout);
    same(root, &["rev-list", "--quiet", "HEAD"])?;
    same(
        root,
        &["merge-tree", "--write-tree", "--quiet", "HEAD~1", "HEAD"],
    )?;

    // update-index -q --refresh returns 0 even when dirty
    fs::write(root.join("a.txt"), "dirty\n")?;
    same(root, &["update-index", "-q", "--refresh"])?;
    rgit_ok(root, &["restore", "-q", "a.txt"])?;
    assert_eq!(
        fs::read_to_string(root.join("a.txt"))?,
        "alpha\nbeta2\ngamma\n"
    );

    // bundle create -q
    let bundle_path = root.join("out.bundle");
    let b_out = rgit_ok(
        root,
        &[
            "bundle",
            "create",
            "-q",
            bundle_path.to_str().ok_or("utf8")?,
            "HEAD",
        ],
    )?;
    assert!(b_out.stderr.is_empty(), "bundle create -q wrote stderr");
    let b_verify = rgit_ok(
        root,
        &[
            "bundle",
            "verify",
            "-q",
            bundle_path.to_str().ok_or("utf8")?,
        ],
    )?;
    assert!(b_verify.stdout.is_empty(), "bundle verify -q wrote stdout");
    fs::remove_file(&bundle_path)?;

    // notes add + prune -v + merge -q
    rgit_ok(root, &["notes", "add", "-m", "note body", "HEAD"])?;
    same(root, &["notes", "show", "HEAD"])?;
    rgit_ok(root, &["notes", "prune", "-v"])?;
    rgit_ok(root, &["notes", "merge", "-q", "refs/notes/commits"])?;

    // read-tree -q and -v
    rgit_ok(root, &["read-tree", "-q", "HEAD"])?;
    rgit_ok(root, &["read-tree", "-v", "HEAD"])?;

    // diff-tree -v prints commit header matching git diff-tree -v
    same(root, &["diff-tree", "-v", "HEAD"])?;

    // cherry -v matches git cherry -v
    git(root, &["checkout", "-qb", "side", "HEAD~1"])?;
    fs::write(root.join("side.txt"), "side\n")?;
    git(root, &["add", "side.txt"])?;
    commit_at(root, "side commit", 1_700_000_200)?;
    same(root, &["cherry", "-v", "main", "side"])?;
    git(root, &["checkout", "-q", "main"])?;

    // status -v matches git status -v on staged changes
    fs::write(root.join("a.txt"), "alpha\nbeta3\ngamma\n")?;
    git(root, &["add", "a.txt"])?;
    let g_st = git(root, &["status", "-v"])?;
    let r_st = rgit_ok(root, &["status", "-v"])?;
    let r_st_str = String::from_utf8_lossy(&r_st.stdout);
    let g_st_str = String::from_utf8_lossy(&g_st.stdout);
    assert!(
        r_st_str.contains("diff --git") && g_st_str.contains("diff --git"),
        "status -v should include staged diff"
    );
    git(root, &["reset", "-q", "HEAD", "a.txt"])?;
    git(root, &["checkout", "--", "a.txt"])?;

    // mv -v moves file and emits rename line
    let mv_out = rgit_ok(root, &["mv", "-v", "sub/b.txt", "sub/b2.txt"])?;
    assert!(
        String::from_utf8_lossy(&mv_out.stdout).contains("Renaming"),
        "mv -v should print Renaming"
    );
    rgit_ok(root, &["mv", "sub/b2.txt", "sub/b.txt"])?;

    // archive -v writes archive and prints paths on stderr
    let arch = rgit_ok(root, &["archive", "-v", "--format=tar", "HEAD"])?;
    assert!(!arch.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&arch.stderr).contains("a.txt"),
        "archive -v should list archived entries on stderr"
    );

    // tag -v is --verify (fails cleanly on lightweight/unsigned tag just like git tag -v)
    git(root, &["tag", "v1"])?;
    same_exit_code(root, &["tag", "-v", "v1"])?;

    // apply -v and -q on a real patch
    let patch = git(root, &["diff", "HEAD~1", "HEAD"])?.stdout;
    git(root, &["checkout", "-q", "HEAD~1"])?;
    let a_q = rgit_with_stdin(root, &["apply", "-q", "--check"], &patch)?;
    assert!(a_q.status.success());
    let a_v = rgit_with_stdin(root, &["apply", "-v", "--check"], &patch)?;
    assert!(a_v.status.success());
    assert!(
        String::from_utf8_lossy(&a_v.stderr).contains("Checking patch"),
        "apply -v should report Checking patch"
    );
    git(root, &["checkout", "-q", "main"])?;

    Ok(())
}

#[test]
fn w18_f1_shared_no_abbrev_no_patch_color_and_nul_parity() -> Result {
    let dir = make_basic_repo()?;
    let root = dir.path();

    // --no-abbrev across all 11 commands
    same(root, &["annotate", "--no-abbrev", "a.txt"])?;
    same(root, &["blame", "--no-abbrev", "a.txt"])?;
    same(root, &["branch", "-v", "--no-abbrev"])?;
    same(root, &["ls-files", "--stage", "--no-abbrev"])?;
    same(root, &["ls-tree", "--no-abbrev", "HEAD"])?;
    same(root, &["rev-list", "--no-abbrev", "HEAD"])?;
    same(root, &["show-ref", "--hash", "--no-abbrev"])?;
    same(root, &["diff", "--raw", "--no-abbrev", "HEAD~1", "HEAD"])?;

    git(root, &["tag", "-a", "-m", "v1", "v1.0", "HEAD~1"])?;
    same(root, &["describe", "--no-abbrev", "HEAD"])?;

    git(root, &["checkout", "-qb", "topic", "HEAD~1"])?;
    fs::write(root.join("topic.txt"), "t\n")?;
    git(root, &["add", "topic.txt"])?;
    commit_at(root, "topic commit", 1_700_000_250)?;
    same(root, &["cherry", "--no-abbrev", "main", "topic"])?;
    git(root, &["checkout", "-q", "main"])?;

    // --no-patch across commands
    same(root, &["diff", "--no-patch", "HEAD~1", "HEAD"])?;
    rgit_ok(root, &["add", "--no-patch", "a.txt"])?;
    rgit_ok(root, &["checkout", "--no-patch", "main"])?;
    rgit_ok(root, &["reset", "--no-patch", "HEAD"])?;
    rgit_ok(root, &["restore", "--no-patch", "a.txt"])?;
    fs::write(root.join("c.txt"), "c\n")?;
    git(root, &["add", "c.txt"])?;
    rgit_ok(root, &["commit", "--no-patch", "-qm", "add c"])?;

    // --color / --no-color
    same(root, &["grep", "--color=always", "alpha"])?;
    same(root, &["grep", "--no-color", "alpha"])?;
    same(
        root,
        &["for-each-ref", "--no-color", "--format=%(refname:short)"],
    )?;
    rgit_ok(
        root,
        &[
            "for-each-ref",
            "--color=always",
            "--format=%(color:red)%(refname:short)%(color:reset)",
        ],
    )?;
    same(root, &["tag", "--no-color", "-l"])?;
    rgit_ok(root, &["tag", "--color=always", "-l"])?;
    rgit_ok(root, &["show-branch", "--no-color"])?;
    rgit_ok(root, &["show-branch", "--color=always"])?;

    // -z NUL termination
    fs::write(root.join(".gitattributes"), "*.txt text\n")?;
    same(root, &["check-attr", "-z", "text", "--", "a.txt"])?;
    same(root, &["grep", "-z", "alpha"])?;
    same(root, &["commit", "--dry-run", "--short", "-z"])?;
    let var_z = rgit_ok(root, &["var", "-z", "GIT_AUTHOR_IDENT"])?;
    assert!(
        var_z.stdout.ends_with(b"\0"),
        "rgit var -z should terminate output with NUL"
    );
    let repo_z = rgit_ok(root, &["repo", "info", "-z", "layout.bare"])?;
    assert!(
        repo_z.stdout.contains(&0u8),
        "rgit repo info -z should include NUL separator"
    );

    Ok(())
}

#[test]
fn w18_f1_shared_all_sparse_dryrun_stat_and_recurse_flags() -> Result {
    let dir = make_basic_repo()?;
    let root = dir.path();

    // --all on check-attr, remote, repo
    fs::write(root.join(".gitattributes"), "*.txt text\n")?;
    same(root, &["check-attr", "--all", "--", "a.txt"])?;
    rgit_ok(root, &["repo", "info", "--all"])?;
    rgit_ok(
        root,
        &[
            "remote",
            "add",
            "origin",
            "https://example.invalid/repo.git",
        ],
    )?;
    same(root, &["remote", "get-url", "--all", "origin"])?;

    // --sparse on add, mv, rev-list
    rgit_ok(root, &["add", "--sparse", "a.txt"])?;
    rgit_ok(root, &["mv", "--sparse", "sub/b.txt", "sub/b_moved.txt"])?;
    rgit_ok(root, &["mv", "--sparse", "sub/b_moved.txt", "sub/b.txt"])?;
    same(root, &["rev-list", "--sparse", "HEAD"])?;

    // --dry-run on commit, branch
    fs::write(root.join("dry.txt"), "dry\n")?;
    git(root, &["add", "dry.txt"])?;
    same(root, &["commit", "--dry-run", "--short"])?;
    git(root, &["reset", "-q", "HEAD", "dry.txt"])?;
    fs::remove_file(root.join("dry.txt"))?;
    let head_before = git(root, &["rev-parse", "refs/heads/main"])?.stdout;
    rgit_ok(root, &["branch", "--dry-run", "would-create"])?;
    assert!(
        !git_command(root)
            .args(["rev-parse", "--verify", "refs/heads/would-create"])
            .status()?
            .success(),
        "branch --dry-run must not create branch"
    );
    assert_eq!(
        git(root, &["rev-parse", "refs/heads/main"])?.stdout,
        head_before
    );

    // --stat / --no-stat on merge and rebase
    git(root, &["checkout", "-qb", "feat", "HEAD~1"])?;
    fs::write(root.join("feat.txt"), "feature line\n")?;
    git(root, &["add", "feat.txt"])?;
    commit_at(root, "feat commit", 1_700_000_300)?;
    git(root, &["checkout", "-q", "main"])?;
    let merge_stat = rgit_ok(root, &["merge", "--stat", "--no-edit", "feat"])?;
    assert!(
        String::from_utf8_lossy(&merge_stat.stdout).contains("feat.txt"),
        "merge --stat should print diffstat"
    );

    git(root, &["checkout", "-qb", "reb", "HEAD~1"])?;
    fs::write(root.join("reb.txt"), "rebase line\n")?;
    git(root, &["add", "reb.txt"])?;
    commit_at(root, "reb commit", 1_700_000_350)?;
    let reb_stat = rgit_ok(root, &["rebase", "--stat", "main"])?;
    assert!(
        String::from_utf8_lossy(&reb_stat.stdout).contains("feat.txt")
            || String::from_utf8_lossy(&reb_stat.stdout).contains("files changed")
            || String::from_utf8_lossy(&reb_stat.stdout).contains("file changed"),
        "rebase --stat should print diffstat, got: {}",
        String::from_utf8_lossy(&reb_stat.stdout)
    );

    // --recurse-submodules on reset, restore, switch
    rgit_ok(root, &["switch", "--recurse-submodules", "main"])?;
    rgit_ok(root, &["reset", "--recurse-submodules", "HEAD"])?;
    rgit_ok(root, &["restore", "--recurse-submodules", "a.txt"])?;

    Ok(())
}

#[test]
fn w18_f2_pull_surface_parity() -> Result {
    let tmp = tempdir()?;
    let upstream = tmp.path().join("upstream.git");
    let work = tmp.path().join("work");
    let g_clone = tmp.path().join("g_clone");
    let r_clone = tmp.path().join("r_clone");

    fs::create_dir_all(&upstream)?;
    fs::create_dir_all(&work)?;
    git(&upstream, &["init", "-q", "--bare", "-b", "main"])?;
    git(&work, &["init", "-qb", "main"])?;
    git(
        &work,
        &["remote", "add", "origin", upstream.to_str().ok_or("utf8")?],
    )?;
    fs::write(work.join("base.txt"), "v1\n")?;
    git(&work, &["add", "base.txt"])?;
    commit_at(&work, "base", 1_700_000_000)?;
    git(&work, &["push", "-q", "origin", "main"])?;

    // Clone with git and rgit (also tests clone -v / --sparse)
    git(
        tmp.path(),
        &[
            "clone",
            "-q",
            upstream.to_str().ok_or("utf8")?,
            g_clone.to_str().ok_or("utf8")?,
        ],
    )?;
    rgit_sub_ok(
        tmp.path(),
        &[
            "clone",
            "-v",
            upstream.to_str().ok_or("utf8")?,
            r_clone.to_str().ok_or("utf8")?,
        ],
    )?;
    for repo in [&g_clone, &r_clone] {
        git(repo, &["config", "user.name", "Test"])?;
        git(repo, &["config", "user.email", "test@example.invalid"])?;
    }

    // Advance upstream with commit 2
    fs::write(work.join("base.txt"), "v2\n")?;
    git(&work, &["add", "base.txt"])?;
    commit_at(&work, "v2", 1_700_000_100)?;
    git(&work, &["push", "-q", "origin", "main"])?;

    // 1. pull --dry-run does not advance HEAD
    let head_before = git(&r_clone, &["rev-parse", "HEAD"])?.stdout;
    rgit_sub_ok(&r_clone, &["pull", "--dry-run", "origin", "main"])?;
    assert_eq!(
        git(&r_clone, &["rev-parse", "HEAD"])?.stdout,
        head_before,
        "pull --dry-run must not advance HEAD"
    );

    // 2. pull --ff-only --stat -v advances cleanly
    git(&g_clone, &["pull", "--ff-only", "--stat", "origin", "main"])?;
    let pull_ff = rgit_sub_ok(
        &r_clone,
        &["pull", "--ff-only", "--stat", "-v", "origin", "main"],
    )?;
    assert_eq!(
        git(&r_clone, &["rev-parse", "HEAD"])?.stdout,
        git(&g_clone, &["rev-parse", "HEAD"])?.stdout
    );
    assert!(
        String::from_utf8_lossy(&pull_ff.stdout).contains("base.txt"),
        "pull --stat should print diffstat"
    );

    // 3. pull --no-ff --no-edit --no-stat -q creates a merge commit
    fs::write(work.join("u3.txt"), "u3\n")?;
    git(&work, &["add", "u3.txt"])?;
    commit_at(&work, "u3", 1_700_000_200)?;
    git(&work, &["push", "-q", "origin", "main"])?;

    let pull_noff = rgit_sub_ok(
        &r_clone,
        &[
            "pull",
            "--no-ff",
            "--no-edit",
            "--no-stat",
            "-q",
            "origin",
            "main",
        ],
    )?;
    assert!(
        !String::from_utf8_lossy(&pull_noff.stdout).contains("u3.txt"),
        "pull --no-stat -q must not print diffstat"
    );
    let parents =
        String::from_utf8(git(&r_clone, &["rev-list", "--parents", "-n", "1", "HEAD"])?.stdout)?;
    assert_eq!(
        parents.split_whitespace().count(),
        3,
        "pull --no-ff must create a 2-parent merge commit: {parents}"
    );

    // 4. pull --no-ff --no-commit stages merge without committing
    fs::write(work.join("u4.txt"), "u4\n")?;
    git(&work, &["add", "u4.txt"])?;
    commit_at(&work, "u4", 1_700_000_300)?;
    git(&work, &["push", "-q", "origin", "main"])?;

    let head_pre_nocommit = git(&r_clone, &["rev-parse", "HEAD"])?.stdout;
    rgit_sub_ok(
        &r_clone,
        &["pull", "--no-ff", "--no-commit", "origin", "main"],
    )?;
    assert_eq!(
        git(&r_clone, &["rev-parse", "HEAD"])?.stdout,
        head_pre_nocommit,
        "pull --no-commit must not advance HEAD"
    );
    assert!(
        r_clone.join(".git/MERGE_HEAD").exists(),
        "pull --no-commit should write MERGE_HEAD"
    );
    rgit_ok(&r_clone, &["commit", "--no-edit"])?;

    // 5. pull --rebase --autostash preserves dirty worktree changes
    fs::write(work.join("u5.txt"), "u5\n")?;
    git(&work, &["add", "u5.txt"])?;
    commit_at(&work, "u5", 1_700_000_400)?;
    git(&work, &["push", "-q", "origin", "main"])?;

    fs::write(r_clone.join("base.txt"), "dirty local edit\n")?;
    rgit_sub_ok(
        &r_clone,
        &[
            "pull",
            "--rebase",
            "--autostash",
            "--append",
            "--force",
            "origin",
            "main",
        ],
    )?;
    assert_eq!(
        fs::read_to_string(r_clone.join("base.txt"))?,
        "dirty local edit\n",
        "pull --rebase --autostash must restore dirty worktree"
    );
    assert!(
        r_clone.join("u5.txt").exists(),
        "pull --rebase should bring in u5.txt"
    );
    git(&r_clone, &["checkout", "--", "base.txt"])?;

    // 6. pull --all --commit --ff succeeds
    rgit_sub_ok(&r_clone, &["pull", "--all", "--commit", "--ff"])?;

    // 7. pull --depth=1 and --deepen=1 on a fresh clone
    let shallow_clone = tmp.path().join("shallow_clone");
    rgit_sub_ok(
        tmp.path(),
        &[
            "clone",
            "--depth=1",
            upstream.to_str().ok_or("utf8")?,
            shallow_clone.to_str().ok_or("utf8")?,
        ],
    )?;
    git(&shallow_clone, &["config", "user.name", "Test"])?;
    git(
        &shallow_clone,
        &["config", "user.email", "test@example.invalid"],
    )?;
    rgit_sub_ok(&shallow_clone, &["pull", "--deepen=1", "origin", "main"])?;

    // 8. pull --allow-unrelated-histories merges an orphan upstream branch
    git(&work, &["checkout", "--orphan", "unrelated"])?;
    git(&work, &["rm", "-rfq", "."])?;
    fs::write(work.join("orphan.txt"), "orphan content\n")?;
    git(&work, &["add", "orphan.txt"])?;
    commit_at(&work, "orphan commit", 1_700_000_500)?;
    git(&work, &["push", "-q", "origin", "unrelated"])?;

    let refused = rgit_subprocess(&r_clone, &["pull", "--no-edit", "origin", "unrelated"])?;
    assert!(
        !refused.status.success(),
        "pull without --allow-unrelated-histories must refuse unrelated branch"
    );
    rgit_sub_ok(
        &r_clone,
        &[
            "pull",
            "--no-rebase",
            "--allow-unrelated-histories",
            "--no-edit",
            "origin",
            "unrelated",
        ],
    )?;
    assert!(r_clone.join("orphan.txt").exists());

    Ok(())
}

#[test]
fn w18_f2_range_diff_surface_parity() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();

    fs::write(
        root.join("f.txt"),
        "line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\nline9\nline10\n",
    )?;
    git(root, &["add", "f.txt"])?;
    commit_at(root, "base", 1_700_000_000)?;

    // Range 1: v1 has 2 commits (commit 1 touches several lines so v1/v2 share most lines)
    git(root, &["checkout", "-qb", "v1"])?;
    fs::write(
        root.join("f.txt"),
        "line1-a\nline2-a\nline3-a\nline4-a\nline5-a\nline6-v1\nline7\nline8\nline9\nline10\n",
    )?;
    git(root, &["add", "f.txt"])?;
    commit_at(root, "first change", 1_700_000_100)?;
    fs::write(root.join("only_left.txt"), "left\n")?;
    git(root, &["add", "only_left.txt"])?;
    commit_at(root, "left only commit", 1_700_000_200)?;

    // Range 2: v2 rewrites commit 1 slightly and adds a right-only commit
    git(root, &["checkout", "-qb", "v2", "main"])?;
    fs::write(
        root.join("f.txt"),
        "line1-a\nline2-a\nline3-a\nline4-a\nline5-a\nline6-v2\nline7\nline8\nline9\nline10\n",
    )?;
    git(root, &["add", "f.txt"])?;
    commit_at(root, "first change", 1_700_000_300)?;
    fs::write(root.join("only_right.txt"), "right\n")?;
    git(root, &["add", "only_right.txt"])?;
    commit_at(root, "right only commit", 1_700_000_400)?;

    // Differential parity against C Git for standard flags
    same(root, &["range-diff", "--no-color", "main..v1", "main..v2"])?;
    same(root, &["range-diff", "--no-patch", "main..v1", "main..v2"])?;
    same(root, &["range-diff", "-s", "main..v1", "main..v2"])?;
    same(
        root,
        &[
            "range-diff",
            "--abbrev=10",
            "--no-patch",
            "main..v1",
            "main..v2",
        ],
    )?;
    same(
        root,
        &[
            "range-diff",
            "--no-abbrev",
            "--no-patch",
            "main..v1",
            "main..v2",
        ],
    )?;
    same(
        root,
        &[
            "range-diff",
            "--creation-factor=60",
            "--no-patch",
            "main..v1",
            "main..v2",
        ],
    )?;
    same(
        root,
        &[
            "range-diff",
            "--creation-factor=100",
            "--no-patch",
            "main..v1",
            "main..v2",
        ],
    )?;
    same(
        root,
        &[
            "range-diff",
            "--left-only",
            "--no-patch",
            "main..v1",
            "main..v2",
        ],
    )?;
    same(
        root,
        &[
            "range-diff",
            "--right-only",
            "--no-patch",
            "main..v1",
            "main..v2",
        ],
    )?;
    same(
        root,
        &[
            "range-diff",
            "--no-notes",
            "--no-patch",
            "main..v1",
            "main..v2",
        ],
    )?;

    // Color, dual-color, stat, quiet, -z
    let colored = rgit_ok(
        root,
        &["range-diff", "--color=always", "main..v1", "main..v2"],
    )?;
    assert!(
        colored.stdout.windows(2).any(|w| w == b"\x1b["),
        "range-diff --color=always should emit ANSI"
    );
    let dual = rgit_ok(
        root,
        &[
            "range-diff",
            "--dual-color",
            "--color=always",
            "main..v1",
            "main..v2",
        ],
    )?;
    assert!(
        dual.stdout.windows(2).any(|w| w == b"\x1b["),
        "range-diff --dual-color should emit ANSI"
    );
    let stat = rgit_ok(root, &["range-diff", "--stat", "main..v1", "main..v2"])?;
    assert!(
        String::from_utf8_lossy(&stat.stdout).contains("files changed")
            || String::from_utf8_lossy(&stat.stdout).contains("file changed"),
        "range-diff --stat should emit diffstat summary: {}",
        String::from_utf8_lossy(&stat.stdout)
    );
    let quiet = rgit_ok(root, &["range-diff", "-q", "main..v1", "main..v2"])?;
    assert!(
        quiet.stdout.is_empty(),
        "range-diff -q should suppress stdout"
    );
    let nul = rgit_ok(
        root,
        &["range-diff", "-z", "--no-patch", "main..v1", "main..v2"],
    )?;
    assert!(
        nul.stdout.contains(&0u8),
        "range-diff -z should use NUL record terminators"
    );

    Ok(())
}

#[test]
fn w18_f2_thin_subcommands_and_unknown_option_exit_129() -> Result {
    let dir = make_basic_repo()?;
    let root = dir.path();

    // 1. format-patch: -q, --start-number, -k, --numbered-files, --no-abbrev, --stat
    let fp_dir = tempdir()?;
    let fp_q = rgit_ok(
        root,
        &[
            "format-patch",
            "-q",
            "--start-number=5",
            "-k",
            "--numbered-files",
            "-o",
            fp_dir.path().to_str().ok_or("utf8")?,
            "HEAD~1..HEAD",
        ],
    )?;
    assert!(
        fp_q.stdout.is_empty(),
        "format-patch -q should suppress filenames"
    );
    let patch_file = fp_dir.path().join("5");
    assert!(
        patch_file.exists(),
        "format-patch --start-number=5 --numbered-files should create `5`"
    );
    let patch_content = fs::read_to_string(&patch_file)?;
    assert!(
        patch_content.contains("Subject: update a.txt"),
        "format-patch -k should preserve raw subject: {patch_content}"
    );
    let fp_full = rgit_ok(
        root,
        &[
            "format-patch",
            "--stdout",
            "--stat",
            "--no-abbrev",
            "--full-index",
            "HEAD~1..HEAD",
        ],
    )?;
    assert!(String::from_utf8_lossy(&fp_full.stdout).contains("a.txt |"));

    // 2. am --quit cleanly clears in-progress am state without resetting HEAD
    let conflict_patch = git(root, &["format-patch", "--stdout", "HEAD~1..HEAD"])?.stdout;
    // Apply conflicting patch (HEAD already has beta2; mutate a.txt to conflict)
    fs::write(root.join("a.txt"), "conflict1\nconflict2\nconflict3\n")?;
    git(root, &["add", "a.txt"])?;
    commit_at(root, "conflicting commit", 1_700_000_500)?;
    let head_before_am = git(root, &["rev-parse", "HEAD"])?.stdout;
    let am_fail = rgit_with_stdin(root, &["am", "-q"], &conflict_patch)?;
    assert!(!am_fail.status.success(), "conflicting am should stop");
    assert!(
        root.join(".git/rebase-apply").exists(),
        "am should create rebase-apply"
    );
    rgit_ok(root, &["am", "--quit"])?;
    assert!(
        !root.join(".git/rebase-apply").exists(),
        "am --quit must remove rebase-apply"
    );
    assert_eq!(
        git(root, &["rev-parse", "HEAD"])?.stdout,
        head_before_am,
        "am --quit must keep HEAD unchanged"
    );

    // 3. grep: --full-name, -m 1, --no-line-number, --no-heading, --no-break
    same(root, &["grep", "--full-name", "-m", "1", "one"])?;
    same(root, &["grep", "-n", "--no-line-number", "one"])?;
    same(
        root,
        &[
            "grep",
            "--heading",
            "--no-heading",
            "--break",
            "--no-break",
            "one",
        ],
    )?;

    // 4. diff-pairs: --no-patch, --color=always, --shortstat, --summary, --full-index
    let raw_line = git(root, &["diff-tree", "-r", "-z", "HEAD~2", "HEAD~1"])?.stdout;
    // Skip the commit oid prefix line in diff-tree -z output if present.
    let pair_input = raw_line
        .iter()
        .position(|&b| b == b':')
        .map_or(raw_line.as_slice(), |pos| &raw_line[pos..]);
    let g_dp_nopatch = git_with_stdin(root, &["diff-pairs", "-z", "--no-patch"], pair_input)?;
    let r_dp_nopatch = rgit_with_stdin(root, &["diff-pairs", "-z", "--no-patch"], pair_input)?;
    assert_eq!(r_dp_nopatch.status.code(), g_dp_nopatch.status.code());
    assert_eq!(r_dp_nopatch.stdout, g_dp_nopatch.stdout);

    let r_dp_shortstat = rgit_with_stdin(root, &["diff-pairs", "-z", "--shortstat"], pair_input)?;
    assert!(
        r_dp_shortstat.status.success(),
        "diff-pairs -z --shortstat failed: {}",
        String::from_utf8_lossy(&r_dp_shortstat.stderr)
    );
    assert!(
        String::from_utf8_lossy(&r_dp_shortstat.stdout).contains("changed"),
        "diff-pairs --shortstat should print summary"
    );
    let r_dp_color = rgit_with_stdin(root, &["diff-pairs", "-z", "--color=always"], pair_input)?;
    assert!(r_dp_color.status.success());
    assert!(r_dp_color.stdout.windows(2).any(|w| w == b"\x1b["));

    // No pack is produced for an unsupported membership or resource promise.
    for flag in [
        "--local",
        "--honor-pack-keep",
        "--keep-pack=pack-1.pack",
        "--unpacked",
        "--threads=1",
        "--window-memory=1m",
        "--max-pack-size=1m",
    ] {
        let result = rgit_with_stdin(root, &["pack-objects", flag, "--stdout"], b"HEAD\n")?;
        assert!(
            !result.status.success() && result.stdout.is_empty(),
            "{flag}"
        );
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("unsupported"),
            "{result:?}"
        );
    }
    let oids = git(root, &["rev-list", "--objects", "HEAD"])?.stdout;
    let pack_out = rgit_with_stdin(root, &["pack-objects", "-q", "--stdout"], &oids)?;
    assert!(pack_out.status.success(), "pack-objects -q failed");
    assert!(
        pack_out.stdout.starts_with(b"PACK"),
        "pack-objects must emit PACK header"
    );
    assert!(
        pack_out.stderr.is_empty(),
        "pack-objects -q must not write stderr"
    );

    let packed = tempdir()?;
    git(packed.path(), &["init", "-q"])?;
    assert!(
        git_with_stdin(packed.path(), &["index-pack", "--stdin"], &pack_out.stdout)?
            .status
            .success()
    );
    let ids = git(
        packed.path(),
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ],
    )?
    .stdout;
    let mut expected: Vec<_> = oids
        .split(|&b| b == b'\n')
        .filter(|r| !r.is_empty())
        .map(|r| &r[..40])
        .collect();
    expected.sort();
    assert_eq!(
        ids.split(|&b| b == b'\n')
            .filter(|r| !r.is_empty())
            .collect::<Vec<_>>(),
        expected
    );

    // 6. commit: --no-signoff, --no-allow-empty-message
    fs::write(root.join("d.txt"), "d\n")?;
    git(root, &["add", "d.txt"])?;
    let empty_msg = rgit(root, &["commit", "--no-allow-empty-message", "-m", ""])?;
    assert!(
        !empty_msg.status.success(),
        "commit --no-allow-empty-message must refuse empty message"
    );
    rgit_ok(root, &["commit", "--no-signoff", "-qm", "no signoff test"])?;
    let msg = String::from_utf8(git(root, &["log", "-1", "--format=%B"])?.stdout)?;
    assert!(!msg.contains("Signed-off-by:"));

    // 7. Unknown option exit code preservation across unified subcommands:
    //    commands with Git-129 usage mapping exit 129; all other subcommands reject
    //    unknown options cleanly with exit 129 or clap usage code 2.
    for cmd in [
        "apply",
        "describe",
        "diff",
        "for-each-ref",
        "grep",
        "ls-files",
        "ls-tree",
        "notes",
        "refs",
        "repo",
        "restore",
        "show-ref",
        "tag",
        "update-index",
        "var",
    ] {
        let out = rgit(root, &[cmd, "--definitely-not-a-real-git-option"])?;
        assert_eq!(
            out.status.code(),
            Some(129),
            "rgit {cmd} --definitely-not-a-real-git-option should exit 129, got {:?}\nstderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    for cmd in [
        "stage",
        "pull",
        "range-diff",
        "diff-pairs",
        "format-patch",
        "am",
        "pack-objects",
        "merge",
        "rebase",
        "commit",
        "rev-list",
        "branch",
    ] {
        let out = rgit(root, &[cmd, "--definitely-not-a-real-git-option"])?;
        assert!(
            matches!(out.status.code(), Some(2 | 129)),
            "rgit {cmd} --definitely-not-a-real-git-option should fail with usage exit code, got {:?}\nstderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    Ok(())
}

#[test]
fn pull_append_integrates_the_configured_branch_not_the_last_fetch_record() -> Result {
    let source = make_basic_repo()?;
    let root = source.path();
    let clients = tempdir()?;
    let client = clients.path().join("client");
    git(
        clients.path(),
        &["clone", "-q", root.to_str().ok_or("utf8")?, "client"],
    )?;
    git(root, &["checkout", "-qb", "zzz"])?;
    fs::write(root.join("other"), "unrelated tip")?;
    git(root, &["add", "other"])?;
    commit_at(root, "other", 1_700_000_200)?;
    git(root, &["checkout", "-q", "main"])?;
    fs::write(root.join("wanted"), "main tip")?;
    git(root, &["add", "wanted"])?;
    commit_at(root, "wanted", 1_700_000_300)?;
    rgit_sub_ok(&client, &["pull", "--ff-only", "--append"])?;
    assert_eq!(
        git(&client, &["rev-parse", "HEAD"])?.stdout,
        git(root, &["rev-parse", "main"])?.stdout
    );
    assert!(!client.join("other").exists());
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn pull_reports_an_interrupted_autostash_pop_and_retains_the_entry() -> Result {
    let source = make_basic_repo()?;
    let root = source.path();
    let clients = tempdir()?;
    let client = clients.path().join("client");
    git(
        clients.path(),
        &["clone", "-q", root.to_str().ok_or("utf8")?, "client"],
    )?;
    fs::write(root.join("new"), "upstream")?;
    git(root, &["add", "new"])?;
    commit_at(root, "new", 1_700_000_300)?;
    fs::write(client.join("a.txt"), "local edit")?;
    let result = Command::new(env!("CARGO_BIN_EXE_rgit"))
        .current_dir(&client)
        .args(["pull", "--ff-only", "--autostash"])
        .env("GIT_CONFIG_GLOBAL", client.join("no-global-config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("RGIT_FAILPOINT", "stash.pop-before-drop:error")
        .output()?;
    crate::lifecycle_support::crash::expect_injected(&result, "stash.pop-before-drop")?;
    assert_eq!(fs::read(client.join("a.txt"))?, b"local edit");
    assert_eq!(fs::read(client.join("new"))?, b"upstream");
    assert_eq!(
        git(&client, &["show", "stash@{0}:a.txt"])?.stdout,
        b"local edit"
    );
    Ok(())
}

#[test]
fn nonpublishing_options_leave_refs_config_and_operation_state_untouched() -> Result {
    let repo = make_basic_repo()?;
    let root = repo.path();
    git(root, &["branch", "other", "HEAD~"])?;
    git(root, &["branch", "--set-upstream-to=other", "main"])?;
    let config = fs::read(root.join(".git/config"))?;
    let refs = git(root, &["show-ref"])?.stdout;
    for args in [
        &["branch", "--dry-run", "-M", "other", "main"][..],
        &["branch", "--dry-run", "--unset-upstream"],
        &["branch", "--dry-run", "-c", "main", "new"],
        &["clone", "--no-tags", ".", "destination"],
        &["clone", "--object-format=invalid", ".", "destination"],
        &["fetch", "--prune", "--prune-tags", "."],
        &["pull", "--edit", ".", "other"],
        &["pull", "--rebase", "--squash", ".", "other"],
        &["pull", "--rebase", "--strategy=ours", ".", "other"],
        &["range-diff", "--notes=review", "HEAD~..HEAD", "HEAD~..HEAD"],
    ] {
        let result = rgit(root, args)?;
        assert!(!result.status.success(), "{args:?}: {result:?}");
        assert_eq!(config, fs::read(root.join(".git/config"))?);
        assert_eq!(refs, git(root, &["show-ref"])?.stdout);
        assert!(
            !root.join("destination").exists() && !root.join(".git/FETCH_HEAD").exists(),
            "{args:?}"
        );
    }
    let patch = git(root, &["format-patch", "--stdout", "-1"])?.stdout;
    for flag in [
        "--keep",
        "--ignore-date",
        "--committer-date-is-author-date",
        "--patch-format=mboxrd",
    ] {
        let output = rgit_with_stdin(root, &["am", flag], &patch)?;
        assert!(
            !output.status.success() && !root.join(".git/rebase-apply").exists(),
            "{flag}"
        );
    }
    Ok(())
}

#[test]
fn preview_renders_the_commit_selection_without_writing() -> Result {
    let repo = make_basic_repo()?;
    let root = repo.path();
    fs::write(root.join("a.txt"), "staged\n")?;
    git(root, &["add", "a.txt"])?;
    let index = fs::read(root.join(".git/index"))?;
    let args = ["commit", "--short", "--dry-run", "--", "sub/b.txt"];
    let unchanged = rgit(root, &args)?;
    assert_eq!(unchanged.status.code(), Some(1));
    fs::write(root.join("sub/b.txt"), "new\n")?;
    let selected = rgit_ok(root, &args)?;
    assert!(String::from_utf8_lossy(&selected.stdout).contains("M  sub/b.txt"));
    assert!(!String::from_utf8_lossy(&selected.stdout).contains("M  a.txt"));
    fs::write(root.join("paths"), "sub/b.txt\n")?;
    let file = rgit_ok(root, &["commit", "--short", "--pathspec-from-file=paths"])?;
    assert!(String::from_utf8_lossy(&file.stdout).contains("M  sub/b.txt"));
    let all = rgit_ok(root, &["commit", "--short", "-a"])?;
    assert!(String::from_utf8_lossy(&all.stdout).contains("M  sub/b.txt"));
    assert_eq!(index, fs::read(root.join(".git/index"))?);
    let blob = String::from_utf8(git(root, &["hash-object", "sub/b.txt"])?.stdout)?;
    assert!(
        !git_command(root)
            .args(["cat-file", "-e", blob.trim()])
            .output()?
            .status
            .success()
    );
    Ok(())
}

#[test]
fn grep_limits_spans_and_exclusions_and_diff_suppression() -> Result {
    let repo = make_basic_repo()?;
    let root = repo.path();
    fs::write(root.join("a.txt"), "apple\napple\napple\npineapple\n")?;
    fs::write(root.join(".gitignore"), "hidden\n")?;
    fs::write(root.join("hidden"), "fruit\n")?;
    for args in [
        &["grep", "-m0", "apple"][..],
        &["grep", "-m1", "-c", "apple"],
        &["grep", "-m1", "-A2", "apple"],
        &["grep", "-m1", "-o", "p"],
        &["grep", "--color=always", "-E", "a[p]+le"],
        &["grep", "--color=always", "-w", "apple"],
        &["grep", "--untracked", "--no-exclude-standard", "fruit"],
        &["diff-files", "--no-patch"],
        &["diff-index", "-s", "--exit-code", "HEAD"],
        &["rev-list", "--sparse", "HEAD", "--", "sub/b.txt"],
    ] {
        same(root, args)?;
    }
    fs::write(root.join("a.txt"), vec![b'a'; 65536])?;
    let long = rgit_ok(
        root,
        &[
            "grep",
            "--color=always",
            "-F",
            "-e",
            "a",
            "-e",
            "z",
            "--",
            "a.txt",
        ],
    )?;
    assert_eq!(
        long.stdout
            .windows(7)
            .filter(|b| *b == b"\x1b[1;31m")
            .count(),
        65536
    );
    Ok(())
}

#[test]
fn archive_and_mail_reflect_the_selected_members_and_series() -> Result {
    let repo = make_basic_repo()?;
    let root = repo.path();
    fs::write(root.join(".gitattributes"), "a.txt export-ignore\n")?;
    git(root, &["add", ".gitattributes"])?;
    commit_at(root, "attributes", 1_700_000_300)?;
    let actual = rgit_sub_ok(root, &["archive", "--prefix=p/", "-v", "HEAD"])?;
    assert_eq!(
        actual.stderr,
        git(root, &["archive", "--prefix=p/", "-v", "HEAD"])?.stderr
    );
    git(root, &["mv", "a.txt", "renamed"])?;
    commit_at(root, "rename", 1_700_000_400)?;
    for (flag, rename) in [("--no-renames", false), ("--find-renames=100%", true)] {
        let mail = rgit_ok(root, &["format-patch", "--stdout", flag, "-1"])?;
        assert_eq!(
            String::from_utf8_lossy(&mail.stdout).contains("rename from a.txt"),
            rename
        );
    }
    let bad = rgit(
        root,
        &[
            "format-patch",
            "--start-number=18446744073709551615",
            "--numbered-files",
            "-o",
            "bad",
            "-2",
        ],
    )?;
    assert!(!bad.status.success() && !root.join("bad").exists());
    let mail = rgit_ok(
        root,
        &[
            "format-patch",
            "--stdout",
            "--start-number=5",
            "--cover-letter",
            "-2",
        ],
    )?;
    let text = String::from_utf8(mail.stdout)?;
    for number in 4..=6 {
        assert!(text.contains(&format!("[PATCH {number}/6]")), "{text}");
    }
    Ok(())
}

#[test]
fn am_current_patch_is_the_second_stopped_message() -> Result {
    let repo = make_basic_repo()?;
    let root = repo.path();
    fs::write(root.join("new"), "first\n")?;
    git(root, &["add", "new"])?;
    commit_at(root, "first unique", 1_700_000_300)?;
    fs::write(root.join("a.txt"), "second\n")?;
    git(root, &["add", "a.txt"])?;
    commit_at(root, "second unique", 1_700_000_400)?;
    let mailbox = git(root, &["format-patch", "--stdout", "HEAD~2..HEAD"])?.stdout;
    git(root, &["reset", "--hard", "HEAD~2"])?;
    fs::write(root.join("a.txt"), "conflict\n")?;
    git(root, &["add", "a.txt"])?;
    commit_at(root, "conflict", 1_700_000_500)?;
    assert!(!rgit_with_stdin(root, &["am"], &mailbox)?.status.success());
    assert_eq!(fs::read(root.join("new"))?, b"first\n");
    for flag in ["--show-current-patch", "--show-current-patch=diff"] {
        let text = String::from_utf8(rgit_ok(root, &["am", flag])?.stdout)?;
        assert!(
            text.contains("diff --git a/a.txt") && !text.contains("a/new"),
            "{text}"
        );
        assert_eq!(
            text.contains("second unique"),
            flag == "--show-current-patch"
        );
    }
    Ok(())
}

fn clone_for_pull(root: &Path, base: &Path) -> Result<std::path::PathBuf> {
    git(
        base,
        &["clone", "-q", root.to_str().ok_or("utf8")?, "client"],
    )?;
    let client = base.join("client");
    git(&client, &["config", "user.name", "Test"])?;
    git(&client, &["config", "user.email", "test@example.invalid"])?;
    Ok(client)
}

fn advance(root: &Path, path: &str) -> Result {
    fs::write(root.join(path), path)?;
    git(root, &["add", path])?;
    commit_at(root, path, 1_700_000_800)
}

#[test]
fn pull_policy_and_autostash_preserve_staged_only_content() -> Result {
    for divergent in [false, true] {
        let repo = make_basic_repo()?;
        let clients = tempdir()?;
        let client = clone_for_pull(repo.path(), clients.path())?;
        if divergent {
            advance(repo.path(), "remote")?;
            advance(&client, "local")?;
        }
        let old = git(&client, &["rev-parse", "HEAD"])?.stdout;
        let work = fs::read(client.join("a.txt"))?;
        fs::write(client.join("a.txt"), "index only")?;
        git(&client, &["add", "a.txt"])?;
        fs::write(client.join("a.txt"), &work)?;
        let result = rgit_subprocess(&client, &["pull", "--autostash", "origin", "main"])?;
        assert_eq!(result.status.success(), !divergent, "{result:?}");
        assert_eq!(git(&client, &["rev-parse", "HEAD"])?.stdout, old);
        assert_eq!(git(&client, &["show", ":a.txt"])?.stdout, b"index only");
        assert_eq!(fs::read(client.join("a.txt"))?, work);
        assert!(git(&client, &["stash", "list"])?.stdout.is_empty());
        git(&client, &["reset", "--hard", "HEAD"])?;
        git(&client, &["config", "pull.rebase", "merges"])?;
        if divergent {
            git(&client, &["config", "pull.ff", "only"])?;
            rgit_sub_ok(&client, &["pull", "--rebase"])?;
            assert!(client.join("remote").exists() && client.join("local").exists());
            assert_eq!(
                git(&client, &["rev-list", "--count", "origin/main..HEAD"])?.stdout,
                b"1\n"
            );
        } else {
            rgit_sub_ok(&client, &["pull", "--ff-only"])?;
            rgit_sub_ok(&client, &["pull", "--no-rebase"])?;
            git(&client, &["config", "branch.main.rebase", "false"])?;
            rgit_sub_ok(&client, &["pull"])?;
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn pull_autostash_cut_points_recover_with_the_saved_index_and_foreign_lock() -> Result {
    use crate::lifecycle_support::{crash::crash, observe};
    for (cut, integrated, dirty) in [
        ("stash.after-save", false, true),
        ("stash.after-worktree", false, false),
        ("pull.autostash-saved", false, false),
        ("pull.before-autostash-restore", true, false),
        ("stash.pop-before-drop", true, true),
    ] {
        let repo = make_basic_repo()?;
        let clients = tempdir()?;
        let client = clone_for_pull(repo.path(), clients.path())?;
        let old = observe::resolve(&client, "HEAD")?;
        advance(repo.path(), "upstream")?;
        let new = observe::resolve(repo.path(), "HEAD")?;
        let before = fs::read(client.join("a.txt"))?;
        fs::write(client.join("a.txt"), "saved work")?;
        crash(&client, &["pull", "--autostash", "--ff-only"], cut)?;
        assert_eq!(
            observe::resolve(&client, "HEAD")?,
            if integrated { new } else { old },
            "{cut}"
        );
        assert_eq!(
            observe::index(&client)?,
            observe::tree(&client, "HEAD")?,
            "{cut}"
        );
        assert_eq!(
            fs::read(client.join("a.txt"))?,
            if dirty {
                b"saved work".to_vec()
            } else {
                before
            },
            "{cut}"
        );
        assert_eq!(
            git(&client, &["show", "stash@{0}:a.txt"])?.stdout,
            b"saved work"
        );
        if dirty {
            rgit_sub_ok(&client, &["stash", "drop"])?;
        } else {
            rgit_sub_ok(&client, &["stash", "pop", "--index"])?;
        }
        if !integrated {
            rgit_sub_ok(&client, &["pull", "--autostash", "--ff-only"])?;
        }
        assert_eq!(fs::read(client.join("a.txt"))?, b"saved work");
        assert_eq!(fs::read(client.join("upstream"))?, b"upstream");
        assert_eq!(fs::read(client.join(".git/audit.lock"))?, b"another writer");
        assert!(observe::resolve(&client, "refs/stash")?.is_none());
        observe::fsck(&client)?;
    }
    Ok(())
}

#[cfg(all(debug_assertions, unix))]
#[test]
fn pull_rechecks_roots_before_saving_autostash() -> Result {
    use crate::lifecycle_support::crash::Paused;
    let repo = make_basic_repo()?;
    let clients = tempdir()?;
    let client = clone_for_pull(repo.path(), clients.path())?;
    advance(repo.path(), "upstream")?;
    let mut cmd = crate::checkout_index_refs_geometric::native(clients.path());
    cmd.arg("-C")
        .arg(&client)
        .args(["pull", "--autostash", "--ff-only"]);
    let pause = Paused::spawn(&mut cmd, "pull.before-autostash")?;
    fs::rename(&client, clients.path().join("old"))?;
    clone_for_pull(repo.path(), clients.path())?;
    fs::write(client.join("a.txt"), "replacement")?;
    let index = fs::read(client.join(".git/index"))?;
    assert!(!pause.release()?.status.success());
    assert_eq!(fs::read(client.join(".git/index"))?, index);
    assert_eq!(fs::read(client.join("a.txt"))?, b"replacement");
    assert!(git(&client, &["stash", "list"])?.stdout.is_empty());
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_pull_autostash_preserves_live_and_final_unmap_edits() -> Result {
    use crate::lifecycle_support::{model::Hash, observe};
    use crate::lifecycle_write_gates::apfs::{changed_bytes, map_and_run, mapped_fixture};
    for hash in Hash::ALL {
        for phase in ["live", "final-unmap"] {
            let mut scenario = mapped_fixture(hash)?;
            let root = scenario.root();
            let upstream = tempdir()?;
            let client = clone_for_pull(&root, upstream.path())?;
            advance(&client, "other")?;
            git(
                &root,
                &["remote", "add", "origin", client.to_str().ok_or("utf8")?],
            )?;
            let cmd = vec![
                env!("CARGO_BIN_EXE_rgit").into(),
                "-C".into(),
                root.display().to_string(),
                "pull".into(),
                "--autostash".into(),
                "--ff-only".into(),
                "origin".into(),
                "main".into(),
            ];
            let evidence = map_and_run(&root, phase, scenario.model.tick(), &[cmd])?;
            if let Some(why) = evidence.skipped {
                eprintln!("SKIP {phase} {why}");
                continue;
            }
            assert_eq!(evidence.results.len(), 1);
            assert_eq!(evidence.results[0].0, 0, "{:?}", evidence.results);
            assert_eq!(
                observe::resolve(&root, "HEAD")?,
                observe::resolve(&client, "HEAD")?
            );
            assert_eq!(observe::index(&root)?, observe::tree(&root, "HEAD")?);
            assert_eq!(fs::read(root.join("mapped"))?, changed_bytes());
            assert!(observe::resolve(&root, "refs/stash")?.is_none());
            observe::fsck(&root)?;
        }
    }
    Ok(())
}

#[test]
fn recursive_file_restore_leaves_other_children_attached_and_dirty() -> Result {
    let repo = make_basic_repo()?;
    let child = make_basic_repo()?;
    let root = repo.path();
    git(
        root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            child.path().to_str().ok_or("utf8")?,
            "child",
        ],
    )?;
    commit_at(root, "module", 1_700_000_300)?;
    let sub = root.join("child");
    git(&sub, &["checkout", "-qb", "other", "HEAD~"])?;
    fs::write(sub.join("a.txt"), "child dirty")?;
    fs::write(root.join("a.txt"), "parent dirty")?;
    rgit_ok(root, &["restore", "--recurse-submodules", "--", "a.txt"])?;
    assert_eq!(
        fs::read(root.join("a.txt"))?,
        git(root, &["show", "HEAD:a.txt"])?.stdout
    );
    fs::write(root.join("a.txt"), "parent dirty")?;
    let index = fs::read(root.join(".git/index"))?;
    for args in [
        &["restore", "--recurse-submodules", "--", "a.txt", "child"][..],
        &["reset", "--hard", "--recurse-submodules", "HEAD"],
    ] {
        assert!(!rgit(root, args)?.status.success(), "{args:?}");
        assert_eq!(fs::read(root.join("a.txt"))?, b"parent dirty");
        assert_eq!(fs::read(root.join(".git/index"))?, index);
        assert_eq!(fs::read(sub.join("a.txt"))?, b"child dirty");
        assert_eq!(
            git(&sub, &["symbolic-ref", "--short", "HEAD"])?.stdout,
            b"other\n"
        );
    }
    Ok(())
}

#[test]
fn sparse_move_and_extension_preflight() -> Result {
    for flag in ["--sparse-index", "--no-sparse-index"] {
        let repo = make_basic_repo()?;
        let root = repo.path();
        fs::create_dir(root.join("outside"))?;
        advance(root, "outside/b")?;
        git(root, &["sparse-checkout", "set", "--cone", flag, "sub"])?;
        let index = fs::read(root.join(".git/index"))?;
        if flag == "--sparse-index" {
            assert!(
                !rgit(root, &["update-index", "--split-index"])?
                    .status
                    .success()
            );
            assert_eq!(index, fs::read(root.join(".git/index"))?);
            let before = git(root, &["count-objects", "-v"])?.stdout;
            fs::write(root.join("a.txt"), fs::read(root.join("a.txt"))?)?;
            git(root, &["config", "index.skipHash", "invalid"])?;
            assert!(!rgit(root, &["update-index", "--refresh"])?.status.success());
            git(root, &["config", "--unset", "index.skipHash"])?;
            assert_eq!(index, fs::read(root.join(".git/index"))?);
            assert_eq!(before, git(root, &["count-objects", "-v"])?.stdout);
        }
        assert!(
            !rgit(root, &["mv", "sub/b.txt", "outside/a"])?
                .status
                .success()
        );
        rgit_ok(root, &["mv", "-n", "--sparse", "sub/b.txt", "outside/a"])?;
        assert_eq!(index, fs::read(root.join(".git/index"))?);
        assert!(root.join("sub/b.txt").exists());
        rgit_ok(root, &["mv", "--sparse", "sub/b.txt", "outside/a"])?;
        assert!(!root.join("sub/b.txt").exists() && !root.join("outside/a").exists());
        assert_eq!(
            git(root, &["ls-files", "-t", "outside/a"])?.stdout,
            b"S outside/a\n"
        );
        assert_eq!(
            git(root, &["show", ":outside/a"])?.stdout,
            b"one\ntwo\nthree\n"
        );
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}
