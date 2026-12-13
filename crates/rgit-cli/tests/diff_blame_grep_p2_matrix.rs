//! PWR-704. Independent fixtures based on suite names and black-box Git behavior.
use crate::support::{Result, git, git_command, rgit};
use std::{fs, path::Path};
use tempfile::{TempDir, tempdir};

fn init(hash: &str) -> Result<TempDir> {
    let dir = tempdir()?;
    git(dir.path(), &["init", "-b", "main", "--object-format", hash])?;
    git(dir.path(), &["config", "core.autocrlf", "false"])?;
    Ok(dir)
}

fn commit(root: &Path, subject: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-m", subject])?;
    Ok(())
}

fn base(data: impl AsRef<[u8]>) -> Result<TempDir> {
    let dir = init("sha1")?;
    fs::write(dir.path().join("ledger"), data)?;
    commit(dir.path(), "open")?;
    Ok(dir)
}

fn compare(root: &Path, args: &[&str], code: i32) -> Result<Vec<u8>> {
    let expected = git_command(root).args(args).output()?;
    let actual = rgit(root, args)?;
    assert_eq!(
        expected.status.code(),
        Some(code),
        "git {args:?} {expected:?}"
    );
    assert_eq!(actual.status.code(), Some(code), "rgit {args:?} {actual:?}");
    assert!(
        actual.stdout == expected.stdout && actual.stderr == expected.stderr,
        "{args:?}\ngit {expected:?}\nrgit {actual:?}"
    );
    Ok(expected.stdout)
}

fn check(root: &Path, args: &[&str]) -> Result {
    assert!(!compare(root, args, 0)?.is_empty(), "{args:?}");
    Ok(())
}

// upstream=t4000
// upstream=t4002
#[test]
fn index_formats_rename_and_word_changes() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        fs::write(root.join("old name"), "ship\n")?;
        fs::write(root.join("memo"), "one green sail\n")?;
        commit(root, "initial")?;
        git(root, &["mv", "old name", "new name"])?;
        fs::write(root.join("memo"), "one blue sail\n")?;
        git(root, &["add", "memo"])?;
        fs::write(root.join("memo"), "one red sail\n")?;
        for args in [
            &["diff", "--cached", "--raw", "-z", "-M"][..],
            &["diff", "--cached", "--name-status", "-M"],
            &["diff-index", "--cached", "-z", "HEAD"],
            &["diff", "--word-diff=plain"],
            &["diff", "--word-diff=porcelain", "HEAD"],
        ] {
            check(root, args)?;
        }
        compare(root, &["diff", "--quiet"], 1)?;
    }
    Ok(())
}

// upstream=t4008
// upstream=t4022
#[test]
fn rewrite_and_reuse_source() -> Result {
    let original = "cargo_manifest_item_101\n".repeat(80);
    let dir = base(&original)?;
    let root = dir.path();
    fs::write(root.join("ledger"), "weather_station_update\n".repeat(72))?;
    git(root, &["add", "ledger"])?;
    check(root, &["diff", "--cached", "-B", "--summary"])?;
    check(root, &["diff", "--cached", "-B"])?;
    fs::write(root.join("archive"), original)?;
    git(root, &["add", "archive"])?;
    check(root, &["diff", "--cached", "-B", "-M", "--name-status"])?;
    check(root, &["diff", "--cached", "-B", "-M", "--summary"])?;
    Ok(())
}

// upstream=t4019
#[test]
fn whitespace_exit_bits_and_override() -> Result {
    let dir = base("intro\n")?;
    let root = dir.path();
    fs::write(root.join("ledger"), "intro\nadded  \n")?;
    for (flag, code) in [("--exit-code", 3), ("--no-color", 2)] {
        assert!(!compare(root, &["diff", "--check", flag], code)?.is_empty());
    }
    compare(
        root,
        &["-c", "core.whitespace=-trailing-space", "diff", "--check"],
        0,
    )?;
    Ok(())
}

// upstream=t4030
// upstream=t4042
#[test]
fn raw_textconv_opt_out_does_not_populate_notes() -> Result {
    let dir = base(b"ore\0raw\n")?;
    let root = dir.path();
    fs::write(root.join(".gitattributes"), "ledger diff=sample\n")?;
    git(
        root,
        &["config", "diff.sample.textconv", "nonexistent-test-driver"],
    )?;
    git(root, &["config", "diff.sample.cachetextconv", "true"])?;
    fs::write(root.join("ledger"), b"ore\0washed\n")?;
    commit(root, "wash")?;
    // A configured driver would require external execution. Do not
    // pretend a raw patch is converted or publish a cache entry.
    let refused = rgit(root, &["diff", "HEAD^", "HEAD", "--", "ledger"])?;
    assert_eq!(refused.status.code(), Some(128), "{refused:?}");
    assert!(refused.stdout.is_empty());
    assert!(String::from_utf8(refused.stderr)?.contains("--no-textconv"));
    check(
        root,
        &[
            "diff",
            "--textconv",
            "HEAD^",
            "HEAD",
            "--",
            ".gitattributes",
        ],
    )?;
    for (a, b) in [("HEAD^", "HEAD"), ("HEAD", "HEAD^")] {
        check(root, &["diff", "--no-textconv", a, b])?;
        check(root, &["diff", "--no-textconv", "--numstat", a, b])?;
    }
    assert!(
        git(root, &["for-each-ref", "refs/notes/textconv"])?
            .stdout
            .is_empty()
    );
    Ok(())
}

fn sections() -> Result<TempDir> {
    let dir =
        base("start()\n  one\n  two\n  three\n  four\n  five\n  six\n  seven\nend()\n  eight\n")?;
    fs::write(
        dir.path().join("ledger"),
        "start()\n  one\n  TWO\n  three\n  four\n  five\n  SIX\n  seven\nend()\n  eight\n",
    )?;
    Ok(dir)
}

// upstream=t4032
// upstream=t4055
#[test]
fn adjacent_hunks_and_configured_context() -> Result {
    let dir = sections()?;
    let root = dir.path();
    for limit in [
        "--inter-hunk-context=0",
        "--inter-hunk-context=1",
        "--inter-hunk-context=3",
    ] {
        check(root, &["diff", "-U1", limit])?;
    }
    git(root, &["config", "diff.context", "0"])?;
    check(root, &["diff"])?;
    git(root, &["config", "diff.interHunkContext", "3"])?;
    check(root, &["diff"])?;
    check(root, &["diff", "-U1", "--inter-hunk-context=0"])?;
    Ok(())
}

// upstream=t4051
#[test]
fn whole_function_with_two_edits() -> Result {
    let dir = sections()?;
    let root = dir.path();
    check(root, &["diff", "-W", "-U0"])?;
    fs::write(root.join(".gitattributes"), "ledger diff=section\n")?;
    git(
        root,
        &["config", "diff.section.xfuncname", "^  (one|seven)"],
    )?;
    check(root, &["diff", "--function-context", "-U0"])?;
    Ok(())
}

// upstream=t4039
#[test]
fn assume_unchanged_hides_worktree_only() -> Result {
    let dir = base("one\n")?;
    let root = dir.path();
    fs::write(root.join("ledger"), "staged\n")?;
    git(root, &["add", "ledger"])?;
    git(root, &["update-index", "--assume-unchanged", "ledger"])?;
    fs::write(root.join("ledger"), "unstaged\n")?;
    compare(root, &["diff", "--exit-code"], 0)?;
    check(root, &["diff", "HEAD"])?;
    check(root, &["diff", "--cached"])?;
    Ok(())
}

fn hierarchy() -> Result<TempDir> {
    let dir = init("sha1")?;
    let root = dir.path();
    for name in ["port", "inland"] {
        fs::create_dir(root.join(name))?;
    }
    for name in [
        "port/very-long-destination",
        "port/another-route",
        "inland/station",
        "log",
    ] {
        fs::write(root.join(name), "closed\n")?;
    }
    commit(root, "closed")?;
    for name in [
        "port/very-long-destination",
        "port/another-route",
        "inland/station",
        "log",
    ] {
        fs::write(root.join(name), format!("open {name}\n"))?;
    }
    Ok(dir)
}

// upstream=t4045
#[test]
fn relative_paths_and_pickaxe() -> Result {
    let dir = hierarchy()?;
    let root = dir.path();
    let port = root.join("port");
    check(&port, &["diff", "--relative"])?;
    check(root, &["diff", "--relative=port", "--name-status"])?;
    check(root, &["diff", "--relative=port/", "--stat"])?;
    check(&port, &["-c", "diff.relative=true", "diff", "--name-only"])?;
    check(
        &port,
        &[
            "-c",
            "diff.relative=true",
            "diff",
            "--no-relative",
            "--name-only",
        ],
    )?;
    check(root, &["diff", "-Sport", "--name-only"])?;
    check(root, &["diff", "--no-renames", "-Sport", "--name-only"])?;
    compare(
        root,
        &["diff", "--no-index", "-Smissing", "log", "inland/station"],
        0,
    )?;
    compare(
        root,
        &["diff", "--no-index", "-Sinland", "log", "inland/station"],
        1,
    )?;
    check(root, &["diff", "-G^open inland", "--stat"])?;
    check(
        root,
        &[
            "diff",
            "-Sopen.*port",
            "--pickaxe-regex",
            "--pickaxe-all",
            "--name-status",
        ],
    )?;
    compare(root, &["diff", "-Smissing", "--exit-code"], 0)?;
    Ok(())
}

// upstream=t4047
// upstream=t4049
// upstream=t4073
#[test]
fn directory_percentages_and_stat_limits() -> Result {
    let dir = hierarchy()?;
    for arg in [
        "--dirstat=files,0",
        "--dirstat=lines,cumulative,30",
        "--stat=60,16,2",
    ] {
        check(dir.path(), &["diff", arg])?;
    }
    check(
        dir.path(),
        &["diff", "--stat", "--stat-count=1", "--stat-name-width=14"],
    )?;
    Ok(())
}

// upstream=t4063
#[test]
fn packed_blob_operands() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        fs::write(root.join("data"), "winter\n")?;
        commit(root, "old")?;
        fs::write(root.join("data"), "summer\n")?;
        commit(root, "new")?;
        git(root, &["repack", "-ad"])?;
        for option in ["-p", "--raw", "--stat", "--name-status"] {
            check(root, &["diff", option, "HEAD^:data", "HEAD:data"])?;
        }
        let a = String::from_utf8(git(root, &["rev-parse", "HEAD^:data"])?.stdout)?;
        let b = String::from_utf8(git(root, &["rev-parse", "HEAD:data"])?.stdout)?;
        check(root, &["diff", a.trim(), b.trim()])?;
        compare(root, &["diff", "--exit-code", a.trim(), a.trim()], 0)?;
    }
    Ok(())
}

// upstream=t4067
#[test]
fn metadata_diff_does_not_fetch_absent_blob() -> Result {
    let dir = base("available\n")?;
    let root = dir.path();
    let missing = "ba".repeat(20);
    git(
        root,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{missing},ledger"),
        ],
    )?;
    git(root, &["config", "remote.origin.promisor", "true"])?;
    git(
        root,
        &["config", "remote.origin.partialclonefilter", "blob:none"],
    )?;
    check(root, &["diff", "--cached", "--raw"])?;
    check(root, &["diff-index", "--cached", "--name-only", "HEAD"])?;
    assert!(!root.join(".git/objects/ba").join(&missing[2..]).exists());
    Ok(())
}

fn divergent(binary: bool) -> Result<TempDir> {
    let dir = base("water\n")?;
    let root = dir.path();
    git(root, &["branch", "side"])?;
    for (branch, content) in [("main", "fresh"), ("side", "salt")] {
        git(root, &["checkout", branch])?;
        let separator = if binary { '\0' } else { ' ' };
        fs::write(root.join("ledger"), format!("{content}{separator}water\n"))?;
        commit(root, content)?;
    }
    git(root, &["checkout", "main"])?;
    let merge = git_command(root).args(["merge", "side"]).output()?;
    assert_eq!(merge.status.code(), Some(1), "{merge:?}");
    Ok(dir)
}

// upstream=t7615
#[test]
fn merge_tree_algorithm_settings() -> Result {
    let dir = base("top\nshared\nline\nshared\nbottom\n")?;
    let root = dir.path();
    git(root, &["branch", "side"])?;
    fs::write(
        root.join("ledger"),
        "new top\nshared\nline\nshared\nbottom\n",
    )?;
    commit(root, "north")?;
    git(root, &["checkout", "side"])?;
    fs::write(
        root.join("ledger"),
        "top\nshared\nline\nshared\nnew bottom\n",
    )?;
    commit(root, "south")?;
    for algorithm in ["patience", "minimal", "histogram", "myers"] {
        check(
            root,
            &[
                "-c",
                &format!("diff.algorithm={algorithm}"),
                "merge-tree",
                "--write-tree",
                "main",
                "side",
            ],
        )?;
    }
    Ok(())
}

// upstream=t4046
#[test]
fn merge_conflict_views_and_alignment() -> Result {
    let dir = divergent(false)?;
    let root = dir.path();
    check(root, &["diff", "--cached"])?;
    for algorithm in ["patience", "histogram", "minimal", "myers"] {
        let setting = format!("diff.algorithm={algorithm}");
        check(root, &["-c", &setting, "diff", "--cc"])?;
        check(root, &["-c", &setting, "diff", "-c"])?;
        check(root, &["-c", &setting, "diff", "HEAD"])?;
    }
    Ok(())
}

// upstream=t4048
#[test]
fn binary_combined_diff() -> Result {
    let dir = divergent(true)?;
    let root = dir.path();
    fs::write(root.join("ledger"), b"brackish\0water\n")?;
    check(root, &["diff", "--cc"])?;
    commit(root, "blend")?;
    for flag in ["--cc", "-c"] {
        check(root, &["diff", flag, "HEAD", "HEAD^", "HEAD^2"])?;
    }
    Ok(())
}

// upstream=t8003
#[test]
fn blame_partial_last_line_and_empty_file() -> Result {
    let dir = base("first\nsecond\nlast")?;
    let root = dir.path();
    fs::write(root.join("empty"), "")?;
    fs::write(root.join("ledger"), "first\nrevised\nlast")?;
    commit(root, "revise")?;
    compare(root, &["blame", "--porcelain", "HEAD", "--", "empty"], 0)?;
    check(root, &["blame", "--line-porcelain", "HEAD", "--", "ledger"])?;
    check(root, &["blame", "-s", "-L", "2,+2", "HEAD", "--", "ledger"])?;
    check(root, &["blame", "-s", "-L", "3,-2", "HEAD", "--", "ledger"])?;
    Ok(())
}

// upstream=t8014
#[test]
fn fuzzy_blame_across_ignored_edit() -> Result {
    let dir = base("north harbor shipping register\nsouth terminal freight volume\n")?;
    let root = dir.path();
    fs::write(
        root.join("ledger"),
        "north harbor shipping registry\nsouth terminal freight volume\n",
    )?;
    commit(root, "spelling")?;
    fs::write(
        root.join("ledger"),
        "north harbor shipping registry\neastbound passengers\n",
    )?;
    commit(root, "route")?;
    for mode in ["-s", "--line-porcelain"] {
        check(
            root,
            &[
                "-c",
                "blame.markIgnoredLines=true",
                "blame",
                mode,
                "--ignore-rev",
                "HEAD^",
                "HEAD",
                "--",
                "ledger",
            ],
        )?;
    }
    Ok(())
}

// upstream=t7811
#[test]
fn grep_open_without_terminal_and_worktree_restriction() -> Result {
    let dir = base("open gate\nclosed gate\n")?;
    let root = dir.path();
    // Unsetting GIT_PAGER can select Git's built-in default pager, which
    // prints the entire file. An empty value explicitly disables paging.
    let mut native = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
    native
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS");
    for (name, mut command) in [("git", git_command(root)), ("rgit", native)] {
        let output = command
            .env("GIT_PAGER", "")
            .env_remove("PAGER")
            .args(["grep", "-O", "open"])
            .output()?;
        assert_eq!(output.status.code(), Some(0), "{name}: {output:?}");
        assert_eq!(output.stdout, b"ledger:open gate\n", "{name}: {output:?}");
        assert!(output.stderr.is_empty(), "{name}: {output:?}");
    }
    compare(
        root,
        &["grep", "--open-files-in-pager=cat", "--cached", "open"],
        128,
    )?;
    compare(
        root,
        &["grep", "--open-files-in-pager=cat", "open", "HEAD"],
        128,
    )?;
    Ok(())
}

// upstream=t7815
#[test]
fn binary_grep_patterns_and_threads() -> Result {
    let dir = base(b"raw\0TOKEN\nplain\n")?;
    let root = dir.path();
    fs::write(root.join("record"), "token ring\nother\n")?;
    git(root, &["add", "record"])?;
    check(root, &["grep", "-i", "token"])?;
    check(root, &["grep", "-I", "-i", "token"])?;
    for threads in ["--threads=0", "--threads=1", "--threads=3"] {
        check(
            root,
            &[
                "grep",
                threads,
                "-a",
                "-n",
                "-i",
                "-E",
                "-e",
                "tok(en|in)",
                "-e",
                "^other",
            ],
        )?;
        check(
            root,
            &[
                "grep", threads, "--cached", "-c", "-F", "-e", "TOKEN", "-e", "ring",
            ],
        )?;
        compare(root, &["grep", threads, "-I", "TOKEN"], 1)?;
    }
    compare(root, &["grep", "--threads=-1", "token"], 128)?;
    let block = "abcdefghijklmno\n".repeat(16384);
    fs::write(
        root.join("record"),
        format!("{block}needle\n{block}needle\n{block}needle\n"),
    )?;
    for n in ["--threads=1", "--threads=3"] {
        check(root, &["grep", n, "-n", "-B2", "-A2", "needle"])?;
    }
    Ok(())
}

// upstream=t7817
#[test]
fn sparse_grep_tree_and_index_include_absent_files() -> Result {
    let dir = hierarchy()?;
    let root = dir.path();
    commit(root, "open")?;
    git(root, &["sparse-checkout", "set", "--cone", "port"])?;
    assert!(!root.join("inland/station").exists());
    compare(root, &["grep", "station"], 1)?;
    check(root, &["grep", "--cached", "station"])?;
    check(root, &["grep", "open", "HEAD"])?;
    check(root, &["grep", "-l", "open"])?;
    Ok(())
}

#[test]
fn submodule_diff_and_recursive_grep() -> Result {
    let child = base("child cargo\n")?;
    let dir = base("parent cargo\n")?;
    let root = dir.path();
    git(
        root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            child.path().to_str().ok_or("temporary directory")?,
            "module",
        ],
    )?;
    commit(root, "attach")?;
    fs::write(root.join("module/ledger"), "changed cargo\n")?;
    for mode in ["--submodule=short", "--submodule=diff"] {
        check(root, &["diff", mode])?;
    }
    check(
        root,
        &["grep", "--threads=2", "--recurse-submodules", "-n", "cargo"],
    )?;
    check(root, &["grep", "--recurse-submodules", "--cached", "cargo"])?;
    Ok(())
}
