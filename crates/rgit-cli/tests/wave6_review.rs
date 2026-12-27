//! Regression fixtures for PR 267. All config destinations are disposable.
use crate::support::{Result, git, git_command, rgit, same};
use crate::w50_read_hotspot_audit::init;
use std::{fs, path::Path};

fn fixture(hash: &str) -> Result<tempfile::TempDir> {
    let dir = init(hash)?;
    let root = dir.path();
    fs::create_dir(root.join("sub"))?;
    for value in ["base", "left", "right", "both"] {
        fs::write(root.join("sub/f"), format!("{value}\n"))?;
        git(root, &["add", "sub/f"])?;
        git(root, &["commit", "-qm", "abcde"])?;
    }
    Ok(dir)
}

fn edit(root: &Path, args: &[&str]) -> Result {
    let local = root.join(".git/config");
    let global = root.join("no-global-config");
    let before = fs::read(&local)?;
    let sentinel = b"[m]\n k = global\n";
    fs::write(&global, sentinel)?;
    let expected = git_command(root).args(args).output()?;
    let after = fs::read(&local)?;
    assert_eq!(fs::read(&global)?, sentinel);
    fs::write(&local, &before)?;
    let actual = rgit(root, args)?;
    assert_eq!(fs::read(&global)?, sentinel, "changed global {args:?}");
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?}: {actual:?}"
    );
    assert_eq!(fs::read(&local)?, after, "{args:?}");
    assert!(!root.join(".git/config.lock").exists());
    fs::write(&local, before)?;
    Ok(())
}

#[test]
fn config_operands_cannot_redirect_writes() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    git(root, &["config", "m.k", "old"])?;
    git(root, &["config", "--add", "m.k", "--global"])?;
    for args in [
        &["config", "--replace-all", "m.k", "new", "--global"][..],
        &["config", "--replace-all", "m.k", "--global"],
        &["config", "--replace-all", "m.k", "--worktree", "--global"],
        &["config", "--replace-all", "m.k", "--", "-x"],
        &["config", "--replace-all", "m.k", "new", "--file=other"],
        &["config", "--replace-all", "m.k", "--replace-all"],
        &["config", "--replace-all", "m.k", "--help"],
    ] {
        edit(root, args)?;
    }
    assert!(!root.join("other").exists());
    Ok(())
}

#[test]
fn config_set_rejects_legacy_edit_actions() -> Result {
    let dir = init("sha1")?;
    git(dir.path(), &["config", "m.k", "old"])?;
    for action in ["--replace-all", "--rename-section"] {
        let key = if action == "--rename-section" {
            "m"
        } else {
            "m.k"
        };
        edit(dir.path(), &["config", "set", action, key, "other"])?;
    }
    Ok(())
}

#[test]
fn worktree_edits_cannot_change_shared_config() -> Result {
    let dir = fixture("sha256")?;
    let root = dir.path();
    git(root, &["config", "m.k", "old"])?;
    git(root, &["worktree", "add", "--detach", "-q", "linked"])?;
    for (action, key) in [("--replace-all", "m.k"), ("--rename-section", "m")] {
        edit(root, &["config", "--worktree", action, key, "other"])?;
    }
    git(root, &["config", "extensions.worktreeConfig", "true"])?;
    let shared = fs::read(root.join(".git/config"))?;
    for path in [root.to_owned(), root.join("linked")] {
        for args in [
            ["config", "--worktree", "--replace-all", "m.k", "new"],
            ["config", "--worktree", "--rename-section", "m", "other"],
        ] {
            let out = rgit(&path, &args)?;
            assert!(out.status.success(), "{out:?}");
        }
        assert_eq!(
            git(&path, &["config", "--worktree", "--get", "other.k"])?.stdout,
            b"new\n"
        );
        assert_eq!(fs::read(root.join(".git/config"))?, shared);
    }
    Ok(())
}

#[test]
fn fixed_replacement_includes_valueless_keys() -> Result {
    let dir = init("sha1")?;
    let file = dir.path().join(".git/config");
    let mut raw = fs::read(&file)?;
    raw.extend_from_slice(b"[m]\n k\n k = old\n");
    fs::write(&file, raw)?;
    for pattern in ["absent", "old", ""] {
        edit(
            dir.path(),
            &[
                "config",
                "--fixed-value",
                "--replace-all",
                "m.k",
                "new",
                pattern,
            ],
        )?;
    }
    Ok(())
}

#[test]
fn missing_split_graph_falls_back_for_bounded_history() -> Result {
    let dir = fixture("sha1")?;
    let root = dir.path();
    git(
        root,
        &["commit-graph", "write", "--reachable", "--split=no-merge"],
    )?;
    let graphs = root.join(".git/objects/info/commit-graphs");
    let id = fs::read_to_string(graphs.join("commit-graph-chain"))?;
    fs::remove_file(graphs.join(format!("graph-{}.graph", id.trim())))?;
    for args in [
        &["log", "-1", "--format=%H", "--no-patch", "-L", "1,1:sub/f"][..],
        &[
            "log",
            "-1",
            "--format=%H",
            "--ancestry-path",
            "HEAD~2..HEAD",
        ],
    ] {
        let expected = git(
            root,
            &[&["-c", "core.commitGraph=false"][..], args].concat(),
        )?;
        let actual = rgit(root, args)?;
        assert!(actual.status.success(), "{args:?} {actual:?}");
        assert_eq!(actual.stdout, expected.stdout);
    }
    Ok(())
}

#[test]
fn rev_parse_validates_the_emitted_path() -> Result {
    let dir = fixture("sha1")?;
    for arg in ["f", "sub/f"] {
        same(
            dir.path(),
            &["rev-parse", "--no-revs", "--prefix", "sub/", arg],
        )?;
    }
    Ok(())
}

#[test]
fn verify_keeps_flags_out_of_single_revision_output() -> Result {
    let dir = fixture("sha256")?;
    for flag in ["--short", "--short=12", "--verify"] {
        same(
            dir.path(),
            &[
                "rev-parse",
                flag,
                "-n",
                "2",
                "--max-count=4",
                "--foo",
                "HEAD",
            ],
        )?;
        same(
            dir.path(),
            &["rev-parse", "--foo", flag, "--no-merges", "HEAD"],
        )?;
    }
    Ok(())
}

#[test]
fn reflog_decorations_include_repeated_tips() -> Result {
    let dir = fixture("sha1")?;
    let root = dir.path();
    git(root, &["tag", "v1"])?;
    git(root, &["reset", "--hard", "HEAD^"])?;
    git(root, &["reset", "--hard", "v1"])?;
    for filter in [
        "--decorate-refs=tags",
        "--decorate-refs-exclude=tags",
        "--decorate-refs=heads",
    ] {
        same(root, &["log", "-g", "-4", filter, "--format=%gD|%D|%d"])?;
    }
    Ok(())
}

#[test]
fn left_padding_precedes_color_sequences() -> Result {
    let dir = fixture("sha1")?;
    for fmt in [
        "%>(10)%C(white red)%s%Creset",
        "%><(11)%Cgreen%s%Creset",
        "%>(9)%Cred%C(bold)%s%Creset",
        "%>(4,trunc)%Cred%s%Creset",
    ] {
        same(
            dir.path(),
            &["log", "-1", "--color=always", &format!("--format={fmt}")],
        )?;
    }
    Ok(())
}

#[test]
fn combined_prefixes_reach_both_renderers() -> Result {
    let dir = fixture("sha1")?;
    let root = dir.path();
    let merge = git(
        root,
        &[
            "commit-tree",
            "HEAD^{tree}",
            "-p",
            "HEAD~1",
            "-p",
            "HEAD~2",
            "-m",
            "merge",
        ],
    )?;
    git(
        root,
        &["tag", "M", std::str::from_utf8(&merge.stdout)?.trim()],
    )?;
    for args in [
        &["diff", "--src-prefix=SRC/", "--dst-prefix=DST/", "M^!"][..],
        &["diff-tree", "--cc", "--no-prefix", "M"],
        &["diff-tree", "--cc", "--dst-prefix=dst/", "M"],
        &["diff", "--no-prefix", "M^!"],
    ] {
        same(root, args)?;
    }
    Ok(())
}

#[test]
fn configured_prefixes_survive_single_side_overrides() -> Result {
    let dir = fixture("sha1")?;
    let root = dir.path();
    fs::write(root.join("sub/f"), "dirty\n")?;
    for arg in [
        "--dst-prefix=custom/",
        "--src-prefix=custom/",
        "--default-prefix",
        "--no-prefix",
    ] {
        same(
            root,
            &[
                "-c",
                "diff.srcPrefix=xx/",
                "-c",
                "diff.dstPrefix=yy/",
                "diff",
                arg,
            ],
        )?;
    }
    Ok(())
}

#[test]
fn repeated_prefix_resets_use_the_last_occurrence() -> Result {
    let dir = fixture("sha1")?;
    for reset in ["--no-prefix", "--default-prefix"] {
        same(
            dir.path(),
            &["diff", reset, "--src-prefix=x/", reset, "HEAD^", "HEAD"],
        )?;
        same(
            dir.path(),
            &["diff-tree", "-p", reset, "--dst-prefix=y/", reset, "HEAD"],
        )?;
    }
    Ok(())
}

#[test]
fn dirstat_by_file_preserves_earlier_parameters() -> Result {
    let dir = fixture("sha1")?;
    let root = dir.path();
    fs::create_dir_all(root.join("big/nested"))?;
    for i in 0..50 {
        fs::write(root.join(format!("big/nested/{i}")), "content\n")?;
    }
    fs::write(root.join("big/file"), "new\n")?;
    fs::write(root.join("sub/f"), "new\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "many"])?;
    for opts in [
        ["--dirstat=0", "--dirstat-by-file"],
        ["--dirstat=0,cumulative", "--dirstat-by-file"],
        ["--dirstat-by-file=0", "--dirstat=cumulative"],
        ["--dirstat-by-file=0", "--dirstat-by-file=cumulative"],
    ] {
        same(root, &["diff", opts[0], opts[1], "HEAD~", "HEAD"])?;
    }
    Ok(())
}
