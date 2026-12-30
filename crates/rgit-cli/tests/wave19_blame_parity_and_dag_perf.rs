//! Wave 19 differential parity regression tests for PWR-1227 (blame
//! `.git-blame-ignore-revs` default behavior vs C Git 2.56.1) and PWR-1234
//! (merge-tree fast path, hex-parent merge-base, first-parent rev-list, and
//! Bloom-accelerated `log --follow -n`).
use crate::support::{Result, git, git_command, rgit};
use std::fs;

#[test]
fn blame_does_not_auto_load_dot_git_blame_ignore_revs_parity() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    git(root, &["config", "user.name", "Wave19"])?;
    git(root, &["config", "user.email", "w19@example.com"])?;

    fs::write(
        root.join("package.json"),
        "{\n  \"name\": \"demo\",\n  \"version\": \"1.0.0\"\n}\n",
    )?;
    git(root, &["add", "package.json"])?;
    git(root, &["commit", "-q", "-m", "initial"])?;

    // Formatting commit that rewrites lines (modeled on vscode's 13f4f052582b).
    fs::write(
        root.join("package.json"),
        "{\n\t\"name\": \"demo\",\n\t\"version\": \"1.0.0\"\n}\n",
    )?;
    git(root, &["add", "package.json"])?;
    git(root, &["commit", "-q", "-m", "reformat"])?;
    let reformat_oid = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
        .trim()
        .to_owned();

    // Commit a root `.git-blame-ignore-revs` listing the formatting commit.
    fs::write(
        root.join(".git-blame-ignore-revs"),
        format!("{reformat_oid}\n"),
    )?;
    fs::write(
        root.join("package.json"),
        "{\n\t\"name\": \"demo\",\n\t\"version\": \"1.0.1\"\n}\n",
    )?;
    git(root, &["add", ".git-blame-ignore-revs", "package.json"])?;
    git(root, &["commit", "-q", "-m", "add ignore-revs and bump"])?;

    // 1. Default `blame package.json`: C Git does NOT auto-read `.git-blame-ignore-revs`.
    let g_default = git(root, &["blame", "package.json"])?;
    let r_default = rgit(root, &["blame", "package.json"])?;
    assert!(g_default.status.success());
    assert!(r_default.status.success());
    assert_eq!(
        r_default.stdout, g_default.stdout,
        "default blame must match git 2.56.1 (not auto-load .git-blame-ignore-revs)"
    );
    assert!(
        String::from_utf8_lossy(&r_default.stdout).contains(&reformat_oid[..8]),
        "formatting commit must still be attributed when blame.ignoreRevsFile is unset"
    );

    // 2. Explicit CLI `--ignore-revs-file .git-blame-ignore-revs` matches C Git.
    let g_flag = git(
        root,
        &[
            "blame",
            "--ignore-revs-file",
            ".git-blame-ignore-revs",
            "package.json",
        ],
    )?;
    let r_flag = rgit(
        root,
        &[
            "blame",
            "--ignore-revs-file",
            ".git-blame-ignore-revs",
            "package.json",
        ],
    )?;
    assert!(g_flag.status.success());
    assert!(r_flag.status.success());
    assert_eq!(r_flag.stdout, g_flag.stdout);
    assert!(
        !String::from_utf8_lossy(&r_flag.stdout).contains(&reformat_oid[..8]),
        "formatting commit must be ignored when --ignore-revs-file is passed"
    );

    // 3. Configured `blame.ignoreRevsFile` and `--ignore-revs-file ""` reset match C Git.
    git(
        root,
        &["config", "blame.ignoreRevsFile", ".git-blame-ignore-revs"],
    )?;
    let g_cfg = git(root, &["blame", "package.json"])?;
    let r_cfg = rgit(root, &["blame", "package.json"])?;
    assert_eq!(r_cfg.stdout, g_cfg.stdout);

    let g_reset = git(root, &["blame", "--ignore-revs-file", "", "package.json"])?;
    let r_reset = rgit(root, &["blame", "--ignore-revs-file", "", "package.json"])?;
    assert_eq!(r_reset.stdout, g_reset.stdout);
    assert_eq!(r_reset.stdout, g_default.stdout);

    // 4. Bare repository with `.git-blame-ignore-revs` in HEAD also does NOT auto-load it.
    let bare = dir.path().join("bare.git");
    git(
        root,
        &["clone", "--bare", "-q", ".", bare.to_str().ok_or("utf8")?],
    )?;
    let g_bare = git(&bare, &["blame", "HEAD", "--", "package.json"])?;
    let r_bare = rgit(&bare, &["blame", "HEAD", "--", "package.json"])?;
    assert!(g_bare.status.success());
    assert!(r_bare.status.success());
    assert_eq!(r_bare.stdout, g_bare.stdout);
    Ok(())
}

#[test]
fn merge_tree_fast_path_df_dir_rename_and_hex_parents_parity() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    git(root, &["config", "user.name", "Wave19"])?;
    git(root, &["config", "user.email", "w19@example.com"])?;

    fs::create_dir_all(root.join("old_dir"))?;
    fs::create_dir_all(root.join("keep"))?;
    for i in 0..32 {
        fs::write(
            root.join(format!("keep/file-{i:02}.txt")),
            format!("unchanged-{i}\n"),
        )?;
    }
    fs::write(root.join("old_dir/a.txt"), "alpha\nline2\n")?;
    fs::write(root.join("old_dir/b.txt"), "beta\nline2\n")?;
    fs::write(root.join("df_target"), "plain file\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-q", "-m", "base"])?;

    // Clean divergent branches with 32 untouched sibling files (exercises zero-alloc unchanged fast path).
    git(root, &["checkout", "-qb", "clean_left", "main"])?;
    fs::write(root.join("keep/file-00.txt"), "left-edit\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-q", "-m", "clean left"])?;

    git(root, &["checkout", "-qb", "clean_right", "main"])?;
    fs::write(root.join("keep/file-01.txt"), "right-edit\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-q", "-m", "clean right"])?;

    // Directory-rename branches alongside untouched siblings.
    git(root, &["checkout", "-qb", "dir_left", "main"])?;
    git(root, &["mv", "old_dir", "new_dir"])?;
    fs::write(root.join("keep/file-00.txt"), "dir-left-edit\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-q", "-m", "dir left"])?;

    git(root, &["checkout", "-qb", "dir_right", "main"])?;
    fs::write(root.join("old_dir/c.txt"), "gamma\n")?;
    fs::write(root.join("keep/file-01.txt"), "dir-right-edit\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-q", "-m", "dir right"])?;

    // Real D/F conflict branches alongside untouched siblings.
    git(root, &["checkout", "-qb", "df_left", "main"])?;
    git(root, &["rm", "-q", "df_target"])?;
    fs::create_dir_all(root.join("df_target"))?;
    fs::write(root.join("df_target/sub.txt"), "inside dir\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-q", "-m", "df left"])?;

    git(root, &["checkout", "-qb", "df_right", "main"])?;
    fs::write(root.join("df_target"), "modified file\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-q", "-m", "df right"])?;

    for (a, b, extra) in [
        ("clean_left", "clean_right", None),
        ("dir_left", "dir_right", None),
        ("df_left", "df_right", Some("--no-messages")),
    ] {
        let mut args = vec!["merge-tree", "--write-tree"];
        if let Some(flag) = extra {
            args.push(flag);
        }
        args.push(a);
        args.push(b);
        let g = git_command(root).args(&args).output()?;
        let r = rgit(root, &args)?;
        assert_eq!(
            r.status.code(),
            g.status.code(),
            "exit code mismatch for {a} vs {b}"
        );
        assert_eq!(r.stdout, g.stdout, "stdout mismatch for {a} vs {b}");
    }

    // Create an actual merge commit and test raw `<hex>^1` `<hex>^2` on merge-base & merge-tree.
    git(root, &["checkout", "-q", "clean_left"])?;
    git(
        root,
        &["merge", "-q", "--no-ff", "clean_right", "-m", "merge"],
    )?;
    git(
        root,
        &["commit-graph", "write", "--reachable", "--changed-paths"],
    )?;
    let merge_hex = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
        .trim()
        .to_owned();
    let p1 = format!("{merge_hex}^1");
    let p2 = format!("{merge_hex}^2");

    let g_mb = git(root, &["merge-base", &p1, &p2])?;
    let r_mb = rgit(root, &["merge-base", &p1, &p2])?;
    assert!(g_mb.status.success());
    assert!(r_mb.status.success());
    assert_eq!(r_mb.stdout, g_mb.stdout);

    let g_mt = git(root, &["merge-tree", "--write-tree", &p1, &p2])?;
    let r_mt = rgit(root, &["merge-tree", "--write-tree", &p1, &p2])?;
    assert!(g_mt.status.success());
    assert!(r_mt.status.success());
    assert_eq!(r_mt.stdout, g_mt.stdout);
    Ok(())
}

#[test]
fn log_follow_max_count_and_first_parent_range_parity() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    git(root, &["config", "user.name", "Wave19"])?;
    git(root, &["config", "user.email", "w19@example.com"])?;

    let base_body: String = (0..20).map(|i| format!("stable line {i}\n")).collect();
    fs::write(root.join("alpha.txt"), &base_body)?;
    git(root, &["add", "alpha.txt"])?;
    git(root, &["commit", "-q", "-m", "create alpha"])?;

    for i in 0..12 {
        fs::write(root.join("noise.txt"), format!("noise {i}\n"))?;
        git(root, &["add", "noise.txt"])?;
        git(root, &["commit", "-q", "-m", &format!("noise {i}")])?;
        if i == 4 {
            fs::write(
                root.join("alpha.txt"),
                format!("{base_body}edit before rename\n"),
            )?;
            git(root, &["add", "alpha.txt"])?;
            git(root, &["commit", "-q", "-m", "edit alpha"])?;
        }
        if i == 8 {
            git(root, &["mv", "alpha.txt", "beta.txt"])?;
            git(root, &["commit", "-q", "-m", "rename alpha to beta"])?;
        }
    }
    fs::write(
        root.join("beta.txt"),
        format!("{base_body}edit before rename\nedit after rename\n"),
    )?;
    git(root, &["add", "beta.txt"])?;
    git(root, &["commit", "-q", "-m", "edit beta"])?;

    for i in 0..10 {
        fs::write(root.join("noise.txt"), format!("tail noise {i}\n"))?;
        git(root, &["add", "noise.txt"])?;
        git(root, &["commit", "-q", "-m", &format!("tail {i}")])?;
    }
    git(
        root,
        &["commit-graph", "write", "--reachable", "--changed-paths"],
    )?;

    let g_follow = git(
        root,
        &[
            "log",
            "--follow",
            "--format=%H %s",
            "-n",
            "5",
            "--",
            "beta.txt",
        ],
    )?;
    let r_follow = rgit(
        root,
        &[
            "log",
            "--follow",
            "--format=%H %s",
            "-n",
            "5",
            "--",
            "beta.txt",
        ],
    )?;
    assert!(g_follow.status.success());
    assert!(r_follow.status.success());
    assert_eq!(r_follow.stdout, g_follow.stdout);

    let g_fp = git(root, &["rev-list", "--first-parent", "HEAD~15..HEAD"])?;
    let r_fp = rgit(root, &["rev-list", "--first-parent", "HEAD~15..HEAD"])?;
    assert!(g_fp.status.success());
    assert!(r_fp.status.success());
    assert_eq!(r_fp.stdout, g_fp.stdout);
    Ok(())
}
