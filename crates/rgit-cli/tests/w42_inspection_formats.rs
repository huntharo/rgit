//! End-to-end C Git differential parity tests for PWR-778 (W42-3):
//! - REQ-DAG-820: Ref-format `%(describe)` options across `for-each-ref`, `refs list`, `branch --format`, `tag --format`
//! - REQ-DAG-821: Ref-format mailmap atoms & `:trim`/`:localpart` combinations
//! - REQ-DAG-822: Combined merge diffs (`--cc` / `-c`) for added, deleted, mode-changed, symlink, binary files
//! - REQ-DAG-823: Diffstat (`--stat`, `--numstat`, `--shortstat`) for unmerged entries and gitlinks
//! - REQ-DAG-824: `--color-moved-ws` / `diff.colorMovedWS` and custom `color.diff.*Moved*` palette slots
//! - REQ-DAG-825: `rev-list --filter-print-omitted`
//! - REQ-DAG-826: `rev-list --objects-edge-aggressive`
//! - REQ-DAG-827: Natural/relative/RFC 2822 approxidate CLI wiring (`log`, `rev-parse`, `reflog expire`, `gc --prune`)

use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

fn isolate(command: &mut Command, root: &Path) {
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES");
}

fn git_cmd(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(root);
    isolate(&mut cmd, root);
    cmd.env("GIT_AUTHOR_NAME", "Old Author")
        .env("GIT_AUTHOR_EMAIL", "old.author@example.invalid")
        .env("GIT_COMMITTER_NAME", "Old Committer")
        .env("GIT_COMMITTER_EMAIL", "old.committer@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
    cmd
}

fn git(root: &Path, args: &[&str]) -> Result<Output> {
    let output = git_cmd(root).args(args).output()?;
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn rgit(root: &Path, args: &[&str]) -> Result<Output> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.arg("-C").arg(root);
    isolate(&mut cmd, root);
    Ok(cmd.args(args).output()?)
}

fn assert_parity(root: &Path, args: &[&str], label: &str) -> Result {
    let expected = git_cmd(root).args(args).output()?;
    let actual = rgit(root, args)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{label} {args:?}: exit code mismatch\nexpected stderr: {}\nactual stderr: {}",
        String::from_utf8_lossy(&expected.stderr),
        String::from_utf8_lossy(&actual.stderr),
    );
    assert_eq!(
        String::from_utf8_lossy(&actual.stdout),
        String::from_utf8_lossy(&expected.stdout),
        "{label} {args:?}: stdout mismatch"
    );
    Ok(())
}

/// REQ-DAG-820: `%(describe)` with `:tags`, `:abbrev=<n>`, `:match=<pat>`, `:exclude=<pat>`
/// across `for-each-ref`, `refs list`, `branch --format`, and `tag --format`.
#[test]
fn ref_format_describe_options_and_commands_match_c_git() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &["init", "-b", "main", &format!("--object-format={hash}")],
        )?;

        fs::write(root.join("a.txt"), "one\n")?;
        git(root, &["add", "a.txt"])?;
        git(root, &["commit", "-m", "c1"])?;
        git(root, &["tag", "-a", "v1.0", "-m", "release 1.0"])?;

        fs::write(root.join("a.txt"), "two\n")?;
        git(root, &["add", "a.txt"])?;
        git(root, &["commit", "-m", "c2"])?;
        git(root, &["tag", "light-v2"])?;

        fs::write(root.join("a.txt"), "three\n")?;
        git(root, &["add", "a.txt"])?;
        git(root, &["commit", "-m", "c3"])?;
        git(root, &["branch", "topic", "HEAD~1"])?;
        git(root, &["branch", "at-tag", "v1.0"])?;

        // Also create a tag pointing to a blob to ensure non-commit objects yield empty %(describe).
        let blob = String::from_utf8(git(root, &["hash-object", "-w", "a.txt"])?.stdout)?;
        git(root, &["tag", "blob-tag", blob.trim()])?;

        let formats = [
            "%(refname:short)|%(describe)",
            "%(refname:short)|%(describe:tags)",
            "%(refname:short)|%(describe:tags=false)",
            "%(refname:short)|%(describe:abbrev=4)",
            "%(refname:short)|%(describe:abbrev=0)",
            "%(refname:short)|%(describe:match=v*)",
            "%(refname:short)|%(describe:exclude=v*)",
            "%(refname:short)|%(describe:tags,match=light-*,abbrev=5)",
            "%(refname:short)|%(*describe)",
        ];
        for fmt in formats {
            let arg = format!("--format={fmt}");
            assert_parity(root, &["for-each-ref", &arg], hash)?;
            assert_parity(root, &["branch", &arg], hash)?;
            assert_parity(root, &["tag", &arg], hash)?;
        }

        // `rgit refs list --format=...` matches `git for-each-ref --format=...`.
        let expected = git(
            root,
            &["for-each-ref", "--format=%(refname:short)|%(describe:tags)"],
        )?;
        let actual = rgit(
            root,
            &["refs", "list", "--format=%(refname:short)|%(describe:tags)"],
        )?;
        assert!(actual.status.success());
        assert_eq!(actual.stdout, expected.stdout);
    }
    Ok(())
}

/// REQ-DAG-821: Mailmap atoms (`authorname:mailmap`, `authoremail:mailmap`,
/// `committername:mailmap`, `committeremail:mailmap`, `taggername:mailmap`,
/// `taggeremail:mailmap`) and `:trim`/`:localpart` combinations match C Git.
#[test]
fn ref_format_mailmap_atoms_and_combinations_match_c_git() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main"])?;
    fs::write(
        root.join(".mailmap"),
        "New Author <new.author@example.invalid> <old.author@example.invalid>\n\
         New Committer <new.committer@example.invalid> <old.committer@example.invalid>\n",
    )?;
    fs::write(root.join("f.txt"), "hello\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "init"])?;
    git(root, &["tag", "-a", "v1", "-m", "tag v1"])?;
    git(root, &["branch", "feature"])?;

    let fmt = concat!(
        "%(refname:short)|",
        "%(authorname)|%(authorname:mailmap)|",
        "%(authoremail)|%(authoremail:mailmap)|",
        "%(authoremail:mailmap,trim)|%(authoremail:trim,mailmap)|",
        "%(authoremail:mailmap,localpart)|%(authoremail:localpart,mailmap)|",
        "%(committername:mailmap)|%(committeremail:mailmap,trim)|",
        "%(taggername:mailmap)|%(taggeremail:mailmap,trim)"
    );
    let arg = format!("--format={fmt}");
    assert_parity(root, &["for-each-ref", &arg], "mailmap")?;
    assert_parity(root, &["branch", &arg], "mailmap")?;
    assert_parity(root, &["tag", &arg], "mailmap")?;

    let expected = git(root, &["for-each-ref", &arg])?;
    let actual = rgit(root, &["refs", "list", &arg])?;
    assert!(actual.status.success());
    assert_eq!(actual.stdout, expected.stdout);
    Ok(())
}

/// REQ-DAG-822: Combined merge diffs (`--cc` and `-c`) handle added, deleted,
/// mode-changed, symlink, and binary files matching C Git.
#[test]
fn combined_merge_diff_added_deleted_mode_symlink_binary_match_c_git() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main"])?;

    fs::write(root.join("del.txt"), "base\n")?;
    fs::write(root.join("mod.txt"), "base\n")?;
    fs::write(root.join("bin.dat"), b"\x00base\x01")?;
    #[cfg(unix)]
    std::os::unix::fs::symlink("target0", root.join("link"))?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "base"])?;

    git(root, &["checkout", "-b", "side"])?;
    fs::write(root.join("del.txt"), "side\n")?;
    fs::write(root.join("mod.txt"), "side\n")?;
    fs::write(root.join("bin.dat"), b"\x00side\x02")?;
    fs::write(root.join("add_one.txt"), "from side\n")?;
    #[cfg(unix)]
    {
        fs::remove_file(root.join("link"))?;
        std::os::unix::fs::symlink("target_side", root.join("link"))?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "side"])?;

    git(root, &["checkout", "main"])?;
    fs::write(root.join("del.txt"), "main\n")?;
    fs::write(root.join("mod.txt"), "main\n")?;
    fs::write(root.join("bin.dat"), b"\x00main\x03")?;
    #[cfg(unix)]
    {
        fs::remove_file(root.join("link"))?;
        std::os::unix::fs::symlink("target_main", root.join("link"))?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "main"])?;

    // Start conflicting merge, then resolve with added, deleted, mode-changed, binary, symlink.
    let _ = git_cmd(root).args(["merge", "side"]).output()?;
    fs::remove_file(root.join("del.txt"))?;
    fs::write(root.join("mod.txt"), "merged\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root.join("mod.txt"), fs::Permissions::from_mode(0o755))?;
    }
    fs::write(root.join("bin.dat"), b"\x00merged\x04")?;
    fs::write(root.join("brand_new.txt"), "brand new in merge\n")?;
    fs::write(root.join("add_one.txt"), "from side modified in merge\n")?;
    #[cfg(unix)]
    {
        fs::remove_file(root.join("link"))?;
        std::os::unix::fs::symlink("target_merged", root.join("link"))?;
    }
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-m", "merge"])?;

    assert_parity(
        root,
        &["diff", "--cc", "HEAD", "HEAD^1", "HEAD^2"],
        "combined --cc",
    )?;
    assert_parity(
        root,
        &["diff", "-c", "HEAD", "HEAD^1", "HEAD^2"],
        "combined -c",
    )?;
    assert_parity(
        root,
        &["diff", "--cc", "--stat", "HEAD", "HEAD^1", "HEAD^2"],
        "combined --stat",
    )?;
    assert_parity(
        root,
        &["diff", "--cc", "--numstat", "HEAD", "HEAD^1", "HEAD^2"],
        "combined --numstat",
    )?;
    assert_parity(
        root,
        &["diff", "--cc", "--shortstat", "HEAD", "HEAD^1", "HEAD^2"],
        "combined --shortstat",
    )?;
    Ok(())
}

/// REQ-DAG-823: Diffstat (`--stat`, `--numstat`, `--shortstat`) completeness
/// for unmerged entries and gitlinks matching C Git.
#[test]
fn diffstat_unmerged_and_gitlink_completeness_match_c_git() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main"])?;

    // Build a tiny submodule repo to get valid gitlink commits.
    let sub_dir = tempfile::tempdir()?;
    git(sub_dir.path(), &["init", "-b", "main"])?;
    fs::write(sub_dir.path().join("s.txt"), "s1\n")?;
    git(sub_dir.path(), &["add", "."])?;
    git(sub_dir.path(), &["commit", "-m", "s1"])?;
    let s1 = String::from_utf8(git(sub_dir.path(), &["rev-parse", "HEAD"])?.stdout)?
        .trim()
        .to_owned();
    fs::write(sub_dir.path().join("s.txt"), "s2\n")?;
    git(sub_dir.path(), &["add", "."])?;
    git(sub_dir.path(), &["commit", "-m", "s2"])?;
    let s2 = String::from_utf8(git(sub_dir.path(), &["rev-parse", "HEAD"])?.stdout)?
        .trim()
        .to_owned();

    // Base commit with normal file + conflict file.
    fs::write(root.join("normal.txt"), "hello\n")?;
    fs::write(root.join("conflict.txt"), "base\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "base"])?;

    // Gitlink add / update / delete diffstat parity.
    git(
        root,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{s1},sub"),
        ],
    )?;
    git(root, &["commit", "-m", "add sub"])?;
    for flag in ["--stat", "--numstat", "--shortstat"] {
        assert_parity(root, &["diff", flag, "HEAD~1", "HEAD"], "add gitlink")?;
    }
    git(
        root,
        &["update-index", "--cacheinfo", &format!("160000,{s2},sub")],
    )?;
    git(root, &["commit", "-m", "update sub"])?;
    for flag in ["--stat", "--numstat", "--shortstat"] {
        assert_parity(root, &["diff", flag, "HEAD~1", "HEAD"], "update gitlink")?;
    }
    git(root, &["rm", "--cached", "sub"])?;
    git(root, &["commit", "-m", "del sub"])?;
    for flag in ["--stat", "--numstat", "--shortstat"] {
        assert_parity(root, &["diff", flag, "HEAD~1", "HEAD"], "del gitlink")?;
    }

    // Create a merge conflict for unmerged diffstat parity.
    git(root, &["checkout", "-b", "side"])?;
    fs::write(root.join("conflict.txt"), "side\n")?;
    git(root, &["add", "conflict.txt"])?;
    git(root, &["commit", "-m", "side"])?;

    git(root, &["checkout", "main"])?;
    fs::write(root.join("conflict.txt"), "main\n")?;
    git(root, &["add", "conflict.txt"])?;
    git(root, &["commit", "-m", "main"])?;

    let _ = git_cmd(root).args(["merge", "side"]).output()?;
    fs::write(root.join("normal.txt"), "hello\nworld\n")?;

    for args in [
        &["diff", "--stat"][..],
        &["diff", "--numstat"],
        &["diff", "--shortstat"],
        &["diff", "--cached", "--stat"],
        &["diff", "--cached", "--numstat"],
        &["diff", "--cached", "--shortstat"],
    ] {
        assert_parity(root, args, "unmerged with markers")?;
    }

    // Also test unmerged path equal to ours (0 files changed when normal.txt reverted).
    fs::write(root.join("conflict.txt"), "main\n")?;
    fs::write(root.join("normal.txt"), "hello\n")?;
    for args in [
        &["diff", "--stat"][..],
        &["diff", "--numstat"],
        &["diff", "--shortstat"],
    ] {
        assert_parity(root, args, "unmerged equal to ours")?;
    }

    // Also test unmerged path deleted from worktree.
    fs::remove_file(root.join("conflict.txt"))?;
    for args in [
        &["diff", "--stat"][..],
        &["diff", "--numstat"],
        &["diff", "--shortstat"],
    ] {
        assert_parity(root, args, "unmerged deleted wt")?;
    }
    Ok(())
}

/// REQ-DAG-824: `--color-moved-ws` / `diff.colorMovedWS` and custom
/// `color.diff.*Moved*` slots match C Git.
#[test]
fn color_moved_ws_and_custom_moved_palette_match_c_git() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main"])?;

    fs::write(
        root.join("m.txt"),
        "head\n    alpha_line_number_one_here   \n    alpha_line_number_two_here\nmid\n",
    )?;
    git(root, &["add", "m.txt"])?;
    git(root, &["commit", "-m", "m1"])?;
    fs::write(
        root.join("m.txt"),
        "head\nmid\n        alpha_line_number_one_here\n        alpha_line_number_two_here\n",
    )?;

    for ws in [
        "no",
        "ignore-space-at-eol",
        "ignore-space-change",
        "ignore-all-space",
        "allow-indentation-change",
    ] {
        let ws_flag = format!("--color-moved-ws={ws}");
        assert_parity(
            root,
            &[
                "diff",
                "--color=always",
                "--color-moved=zebra",
                &ws_flag,
                "--",
                "m.txt",
            ],
            ws,
        )?;
        // Also via diff.colorMovedWS config.
        let cfg = format!("diff.colorMovedWS={ws}");
        assert_parity(
            root,
            &[
                "-c",
                &cfg,
                "diff",
                "--color=always",
                "--color-moved=zebra",
                "--",
                "m.txt",
            ],
            &format!("config {ws}"),
        )?;
    }

    // Invalid combination exits 129 like C Git.
    let bad = rgit(
        root,
        &[
            "diff",
            "--color=always",
            "--color-moved=zebra",
            "--color-moved-ws=ignore-space-at-eol,allow-indentation-change",
            "--",
            "m.txt",
        ],
    )?;
    assert_eq!(bad.status.code(), Some(129));

    // Custom color.diff.*Moved* slots (including Alternative and Dimmed).
    fs::write(
        root.join("z.txt"),
        "h\nalpha line number one here\nalpha line number two here\nbeta line number one here\nbeta line number two here\nk1\nk2\n",
    )?;
    git(root, &["add", "z.txt"])?;
    git(root, &["commit", "-m", "z1"])?;
    fs::write(
        root.join("z.txt"),
        "h\nk1\nbeta line number one here\nbeta line number two here\nk2\nalpha line number one here\nalpha line number two here\n",
    )?;
    let custom_args = [
        "-c",
        "color.diff.oldMoved=red",
        "-c",
        "color.diff.newMoved=green",
        "-c",
        "color.diff.oldMovedAlternative=blue",
        "-c",
        "color.diff.newMovedAlternative=yellow",
        "-c",
        "color.diff.oldMovedDimmed=dim red",
        "-c",
        "color.diff.newMovedDimmed=dim green",
        "-c",
        "color.diff.oldMovedAlternativeDimmed=dim blue",
        "-c",
        "color.diff.newMovedAlternativeDimmed=dim yellow",
        "diff",
        "--color=always",
        "--color-moved=dimmed-zebra",
        "--",
        "z.txt",
    ];
    let out = rgit(root, &custom_args)?;
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("\x1b[2;31m-alpha line number one here\x1b[m"));
    assert!(text.contains("\x1b[2;32m+"));
    // Verify zebra mode uses non-dimmed oldMoved / newMoved / Alternative colors.
    let zebra_args = [
        "-c",
        "color.diff.oldMoved=bold red",
        "-c",
        "color.diff.newMoved=bold green",
        "-c",
        "color.diff.oldMovedAlternative=bold blue",
        "-c",
        "color.diff.newMovedAlternative=bold yellow",
        "diff",
        "--color=always",
        "--color-moved=zebra",
        "--",
        "z.txt",
    ];
    assert_parity(root, &zebra_args, "custom zebra palette")?;
    Ok(())
}

/// REQ-DAG-825: `rev-list --filter-print-omitted` emits `~<oid>` for objects
/// omitted by `--filter=...` while excluding objects emitted via another path.
#[test]
fn rev_list_filter_print_omitted_matches_c_git() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main"])?;

    fs::create_dir_all(root.join("keep"))?;
    fs::create_dir_all(root.join("drop"))?;
    fs::write(root.join("small.txt"), "hi\n")?;
    fs::write(root.join("big.txt"), "x".repeat(200))?;
    // Identical blob placed in both keep/ and drop/ to test sparse:oid inclusion override.
    fs::write(root.join("keep/shared.txt"), "shared content\n")?;
    fs::write(root.join("drop/shared.txt"), "shared content\n")?;
    fs::write(root.join("drop/only_dropped.txt"), "only dropped\n")?;
    fs::write(root.join("sparse-rules"), "keep/\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "c1"])?;

    let split_lines = |bytes: &[u8]| -> (BTreeSet<String>, BTreeSet<String>) {
        let mut emitted = BTreeSet::new();
        let mut omitted = BTreeSet::new();
        for line in String::from_utf8_lossy(bytes).lines() {
            if let Some(oid) = line.strip_prefix('~') {
                omitted.insert(oid.to_owned());
            } else if !line.is_empty() {
                emitted.insert(line.to_owned());
            }
        }
        (emitted, omitted)
    };

    for filter in [
        "--filter=blob:none",
        "--filter=blob:limit=50",
        "--filter=tree:0",
        "--filter=tree:1",
        "--filter=sparse:oid=HEAD:sparse-rules",
        "--filter=object:type=tree",
    ] {
        let args = [
            "rev-list",
            "--objects",
            filter,
            "--filter-print-omitted",
            "HEAD",
        ];
        let expected = git(root, &args)?;
        let actual = rgit(root, &args)?;
        assert!(
            actual.status.success(),
            "rgit {args:?}: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
        let (exp_emit, exp_omit) = split_lines(&expected.stdout);
        let (act_emit, act_omit) = split_lines(&actual.stdout);
        assert_eq!(act_emit, exp_emit, "{filter} emitted set mismatch");
        assert_eq!(act_omit, exp_omit, "{filter} omitted set mismatch");
        // Invariant: omitted and emitted sets must be disjoint!
        for oid in &act_omit {
            assert!(
                !act_emit.iter().any(|line| line.starts_with(oid)),
                "{filter}: {oid} appears in both emitted and omitted"
            );
        }
    }

    // Verify `-z` emits `~<oid>\n` lines just like C Git.
    let z_args = [
        "rev-list",
        "-z",
        "--objects",
        "--filter=blob:none",
        "--filter-print-omitted",
        "HEAD",
    ];
    let z_out = rgit(root, &z_args)?;
    assert!(z_out.status.success());
    let z_str = String::from_utf8_lossy(&z_out.stdout);
    assert!(z_str.contains("\0~") || z_str.contains("\n~"));
    Ok(())
}

/// REQ-DAG-826: `rev-list --objects-edge-aggressive` marks excluded parents and
/// explicit negative tips as `-<oid>` edges and excludes their trees.
#[test]
fn rev_list_objects_edge_aggressive_matches_c_git() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main"])?;

    fs::write(root.join("a.txt"), "a1\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "c1"])?;

    // Branch `side` adds b.txt with the same content `main` will add.
    git(root, &["checkout", "-b", "side"])?;
    fs::write(root.join("b.txt"), "shared_blob\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "s1"])?;

    git(root, &["checkout", "main"])?;
    fs::write(root.join("b.txt"), "shared_blob\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "c2"])?;

    // Orphan branch sharing the exact same tree as c2.
    git(root, &["checkout", "--orphan", "other"])?;
    git(root, &["rm", "-rf", "."])?;
    fs::write(root.join("a.txt"), "a1\n")?;
    fs::write(root.join("b.txt"), "shared_blob\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "o1"])?;

    git(root, &["checkout", "main"])?;

    let to_set = |bytes: &[u8]| -> BTreeSet<String> {
        String::from_utf8_lossy(bytes)
            .lines()
            .map(ToOwned::to_owned)
            .collect()
    };

    for args in [
        &["rev-list", "--objects-edge", "^side", "main"][..],
        &["rev-list", "--objects-edge-aggressive", "^side", "main"],
        &["rev-list", "--objects-edge", "^other", "main"],
        &["rev-list", "--objects-edge-aggressive", "^other", "main"],
        &[
            "rev-list",
            "--objects-edge-aggressive",
            "^side",
            "^other",
            "main",
        ],
    ] {
        let expected = git(root, args)?;
        let actual = rgit(root, args)?;
        assert!(
            actual.status.success(),
            "rgit {args:?}: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
        assert_eq!(
            to_set(&actual.stdout),
            to_set(&expected.stdout),
            "{args:?} mismatch"
        );
    }

    // Confirm --objects-edge-aggressive actually excludes the shared blob that --objects-edge kept.
    let plain = rgit(root, &["rev-list", "--objects-edge", "^side", "main"])?;
    let aggressive = rgit(
        root,
        &["rev-list", "--objects-edge-aggressive", "^side", "main"],
    )?;
    assert!(String::from_utf8_lossy(&plain.stdout).contains("b.txt"));
    assert!(!String::from_utf8_lossy(&aggressive.stdout).contains("b.txt"));
    Ok(())
}

/// CLI integration test for natural, relative & RFC 2822 approxidate parsing across
/// `log --since/--until`, `rev-parse --since/--until`, `reflog expire`, and `gc --prune`.
#[test]
fn approxidate_cli_wiring_since_until_reflog_gc_rev_parse() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main"])?;

    // Commit 1: old (2020-01-01)
    fs::write(root.join("f.txt"), "old\n")?;
    git(root, &["add", "f.txt"])?;
    let out = git_cmd(root)
        .env("GIT_AUTHOR_DATE", "Wed, 01 Jan 2020 00:00:00 +0000")
        .env("GIT_COMMITTER_DATE", "Wed, 01 Jan 2020 00:00:00 +0000")
        .args(["commit", "-m", "old commit"])
        .output()?;
    assert!(out.status.success());

    // Commit 2: recent (2026-12-14 12:34:56 -0500)
    fs::write(root.join("f.txt"), "new\n")?;
    git(root, &["add", "f.txt"])?;
    let out = git_cmd(root)
        .env("GIT_AUTHOR_DATE", "Mon, 14 Dec 2026 12:34:56 -0500")
        .env("GIT_COMMITTER_DATE", "Mon, 14 Dec 2026 12:34:56 -0500")
        .args(["commit", "-m", "recent commit"])
        .output()?;
    assert!(out.status.success());

    // `log --since` / `--until` with RFC 2822 and YYYY/MM/DD dates match C Git.
    assert_parity(
        root,
        &[
            "log",
            "--format=%s",
            "--since=Mon, 14 Dec 2026 00:00:00 -0500",
        ],
        "log --since RFC2822",
    )?;
    assert_parity(
        root,
        &["log", "--format=%s", "--until=2021/01/01"],
        "log --until YYYY/MM/DD",
    )?;
    assert_parity(
        root,
        &["log", "--format=%s", "--after=2026-01-01 00:00:00"],
        "log --after YYYY-MM-DD HH:MM:SS",
    )?;

    // Relative phrases work in `log --since`.
    let rel_log = rgit(root, &["log", "--format=%s", "--since=2 weeks ago"])?;
    assert!(rel_log.status.success());
    let rel_log2 = rgit(
        root,
        &["log", "--format=%s", "--since=1 hour 30 minutes ago"],
    )?;
    assert!(rel_log2.status.success());

    // `rev-parse --since/--after/--until/--before` with RFC 2822 matches C Git exact timestamp.
    assert_parity(
        root,
        &["rev-parse", "--since=Mon, 14 Dec 2026 12:34:56 -0500"],
        "rev-parse --since RFC2822",
    )?;
    assert_parity(
        root,
        &["rev-parse", "--until=Mon, 14 Dec 2026 12:34:56 -0500"],
        "rev-parse --until RFC2822",
    )?;
    for arg in [
        "--since=yesterday",
        "--after=2.weeks.ago",
        "--until=last week",
        "--before=1 hour 30 minutes ago",
    ] {
        let out = rgit(root, &["rev-parse", arg])?;
        assert!(
            out.status.success(),
            "rev-parse {arg}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        let expected_prefix = if arg.starts_with("--since") || arg.starts_with("--after") {
            "--max-age="
        } else {
            "--min-age="
        };
        assert!(
            text.starts_with(expected_prefix),
            "rev-parse {arg} produced {text:?}"
        );
    }

    // `reflog expire --expire=...` accepts natural/relative & RFC 2822 dates.
    for expire in [
        "--expire=yesterday",
        "--expire=1 hour 30 minutes ago",
        "--expire=last month",
        "--expire=Mon, 14 Dec 2026 12:34:56 -0500",
    ] {
        let out = rgit(root, &["reflog", "expire", "--dry-run", expire, "--all"])?;
        assert!(
            out.status.success(),
            "reflog expire {expire}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // `gc --prune=...` accepts natural/relative & RFC 2822 dates.
    let gc_out = rgit(root, &["gc", "--prune=2 weeks ago"])?;
    assert!(
        gc_out.status.success(),
        "gc --prune=2 weeks ago: {}",
        String::from_utf8_lossy(&gc_out.stderr)
    );
    Ok(())
}
