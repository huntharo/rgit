//! Independent fixtures compared with the installed Git.
use crate::support::{Result, git, same};
use std::{fs, path::Path};

fn commit(root: &Path, message: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", message])?;
    Ok(())
}

#[test]
fn patch_mail_and_diff_use_the_selected_attribute_source() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &[
                "init",
                "-q",
                "-b",
                "main",
                &format!("--object-format={hash}"),
            ],
        )?;
        git(root, &["config", "user.name", "Test"])?;
        git(root, &["config", "user.email", "test@example.invalid"])?;
        fs::write(
            root.join(".gitattributes"),
            "*.c diff=cpp\n*.rs diff=rust\n*.dts diff=dts\n",
        )?;
        for value in ["old", "new"] {
            for (file, prefix) in [
                ("test.c", "int handle(void)\n{\nout_drop:"),
                ("test.rs", "pub(crate) fn run() {\n    mod __module_init {{"),
                ("test.dts", "root {\n\tdevice@100 {"),
            ] {
                fs::write(
                    root.join(file),
                    format!("{prefix}\n\t// 1\n\t// 2\n\t// 3\n\t// 4\n\t{value};\n}}\n"),
                )?;
            }
            commit(root, value)?;
        }
        same(root, &["format-patch", "-1", "--stdout", "--no-signature"])?;
        same(
            root,
            &[
                "-c",
                "diff.cpp.xfuncname=^out_drop:",
                "format-patch",
                "-1",
                "--stdout",
                "--signature=Test",
            ],
        )?;
        let bare = tempfile::tempdir()?;
        git(
            root,
            &[
                "clone",
                "-q",
                "--bare",
                ".",
                bare.path().to_str().ok_or("path")?,
            ],
        )?;
        for option in ["-U3", "-U0", "-w", "-b", "--minimal"] {
            same(root, &["diff", option, "HEAD^", "HEAD"])?;
            same(
                bare.path(),
                &["-c", "attr.tree=HEAD", "diff", option, "HEAD^", "HEAD"],
            )?;
        }
    }
    Ok(())
}

#[test]
fn word_diff_tracks_each_file_driver_and_preserves_deleted_whitespace() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    fs::write(
        root.join(".gitattributes"),
        "*.c diff=cpp\n*.rs diff=rust\n*.dts diff=dts\n",
    )?;
    for (old, new, file) in [
        (
            "\t\tunsigned long period = (clock / hz);\n\nkeep\n\tdev->len = (short)period;\n",
            "keep\n\tdev->len = clamp(clock / hz,\n\t\t min, MAX);\n",
            "a b.c",
        ),
        ("\tfn(a);\n", "\tfunc(a);\n", "b.txt"),
        ("\t \n\n\told  \n", "", "c.c"),
        ("\tfoo(a,b);\n", "  foo(a, b); \n", "d.c"),
        ("  \t\n", " \n", "e.txt"),
        (
            "\tif (n >= 3 && x++ != 7) arr[i] <<= 2;\n",
            "\tif (n > 3 && x != 7) arr[j] >>= 2;\n",
            "f.c",
        ),
        (
            "\tlet x = old::call(v);\n",
            "\tlet x = new::call(v);\n",
            "g.rs",
        ),
        (
            "\tclock-names = <&clk 1>;\n",
            "\tclock-rate = <&clk 2>;\n",
            "h.dts",
        ),
        (
            "print(\"0x%lx\", 0xffUL);\n",
            "print(\"1x%lx\", 0xeeUL);\n",
            "fmt.c",
        ),
        ("0..10\n0..=10\n0.10\n", "0..20\n0..=20\n0.20\n", "range.rs"),
        ("let n = 32u32;\n", "let n = 64u32;\n", "integer.rs"),
        ("\t\tfoo();\n", "\t\tbar();\n", "last.c"),
    ] {
        fs::write(root.join(file), old)?;
        git(root, &["add", file])?;
        fs::write(root.join(file), new)?;
    }
    for mode in ["plain", "porcelain", "color"] {
        same(root, &["diff", &format!("--word-diff={mode}")])?;
    }
    Ok(())
}

fn object(root: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(git(root, args)?.stdout)?
        .trim()
        .to_owned())
}

// Construct each snapshot directly so both hashes and any number of parents
// can exercise identical conflicts and content invented during resolution.
fn merge_fixture(root: &Path, hash: &str, n: usize) -> Result {
    git(
        root,
        &[
            "init",
            "-q",
            "-b",
            "main",
            &format!("--object-format={hash}"),
        ],
    )?;
    fs::create_dir(root.join("nested"))?;
    let mut parents: Vec<String> = Vec::new();
    for i in 0..=n {
        let merged = i == n;
        fs::write(
            root.join("nested/resolution"),
            format!("int f(void)\n{{\n  a\n  b\n  c\n  d\n  value {i}\n}}\n"),
        )?;
        // Two independent changes taken from the parents, far enough apart
        // that the dense form omits both.
        fs::write(
            root.join("trivial"),
            format!(
                "{}\na\nb\nc\nd\ne\nf\ng\n{}\n",
                u8::from(i != 0),
                u8::from(i == 1)
            ),
        )?;
        fs::write(
            root.join("one-side"),
            if i == 0 { "left\n" } else { "right\n" },
        )?;
        fs::write(root.join("binary"), [0, i as u8])?;
        // Only one parent has the original path. Diff-tree does not
        // detect the rename by default, while show does.
        if i == 1 {
            fs::remove_file(root.join("original"))?;
        }
        let moved = if i == 0 { "original" } else { "moved" };
        fs::write(
            root.join(moved),
            format!("first line\nsecond line\nthird line\n{i}\n"),
        )?;
        fs::write(root.join("mode"), "mode only\n")?;
        if merged {
            fs::write(root.join("invented"), "evil merge\n")?;
            fs::remove_file(root.join("deleted"))?;
        } else {
            fs::write(root.join("deleted"), "deleted\n")?;
        }
        git(root, &["add", "-A"])?;
        if merged {
            git(root, &["update-index", "--chmod=+x", "mode"])?;
        }
        let tree = object(root, &["write-tree"])?;
        let mut args = vec!["commit-tree", &tree, "-m", "merge fixture"];
        if merged {
            for parent in &parents {
                args.extend(["-p", parent.as_str()]);
            }
            let id = object(root, &args)?;
            git(root, &["update-ref", "refs/heads/main", &id])?;
        } else {
            parents.push(object(root, &args)?);
        }
    }
    Ok(())
}

#[test]
fn combined_merge_output_matches_git() -> Result {
    for (hash, n) in [("sha1", 2), ("sha256", 3)] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        merge_fixture(root, hash, n)?;
        for flag in ["--cc", "-c"] {
            for cmd in ["diff-tree", "show"] {
                for options in [
                    "",
                    "-p",
                    "--no-commit-id",
                    "-p --no-commit-id",
                    "--stat",
                    "-p --stat",
                    "--numstat",
                    "--name-only",
                    "--name-status",
                    "--raw",
                    "--format=%s",
                ] {
                    let mut args = vec![cmd, flag];
                    args.extend(options.split_whitespace());
                    args.push("HEAD");
                    same(root, &args)?;
                }
                same(root, &[cmd, flag, "-p", "HEAD", "--", "nested"])?;
                same(root, &[cmd, flag, "-p", "HEAD", "--", "trivial"])?;
            }
            same(root, &["diff-tree", flag, "--name-status", "-z", "HEAD"])?;
            same(root, &["diff-tree", flag, "--exit-code", "HEAD"])?;
            same(root, &["diff-tree", flag, "--quiet", "HEAD"])?;
            same(root, &["show", flag, "--format=", "HEAD"])?;
            same(root, &["show", flag, "--oneline", "HEAD"])?;
        }
    }
    Ok(())
}

#[test]
fn show_combined_resolved_conflict_and_clean_merge() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    fs::write(root.join("conflict"), "base\n")?;
    commit(root, "base")?;
    git(root, &["checkout", "-qb", "side"])?;
    fs::write(root.join("conflict"), "side\n")?;
    commit(root, "theirs")?;
    git(root, &["checkout", "-q", "main"])?;
    fs::write(root.join("conflict"), "main\n")?;
    commit(root, "ours")?;
    let conflict = crate::support::git_command(root)
        .args(["merge", "--no-edit", "side"])
        .output()?;
    assert_eq!(conflict.status.code(), Some(1));
    fs::write(root.join("conflict"), "hand resolution\n")?;
    commit(root, "resolved")?;
    same(root, &["show", "--cc"])?;
    same(root, &["diff-tree", "-c", "-p", "--no-commit-id", "HEAD"])?;
    git(root, &["checkout", "-qb", "topic"])?;
    fs::write(root.join("topic"), "topic\n")?;
    commit(root, "topic")?;
    git(root, &["checkout", "-q", "main"])?;
    fs::write(root.join("other"), "other\n")?;
    commit(root, "other")?;
    git(root, &["merge", "-q", "--no-edit", "topic"])?;
    for option in ["--cc", "-c"] {
        same(root, &["show", option])?;
        same(root, &["show", option, "--stat"])?;
        same(root, &["show", option, "--name-status"])?;
        same(root, &["diff-tree", option, "--no-commit-id", "HEAD"])?;
    }
    Ok(())
}

#[test]
fn mail_wraps_the_sender_and_scales_the_diffstat_to_72_columns() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    let path = root.join("moderately-long-filename.c");
    for name in ["A Developer With Many Names", "An Author With An Accent é"] {
        let text = (0..120)
            .map(|i| format!("value {i} {name}\n"))
            .collect::<String>();
        fs::write(&path, text)?;
        git(root, &["add", "-A"])?;
        let author = format!("{name} <an-extremely-long-mailbox-for-testing@example.invalid>");
        git(
            root,
            &["commit", "-q", "--author", &author, "-m", "wrapped sender"],
        )?;
        same(root, &["format-patch", "-1", "--stdout", "--no-signature"])?;
    }
    Ok(())
}

#[test]
fn plain_mail_needs_only_the_recorded_author() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    fs::write(root.join("src"), b"first\n")?;
    commit(root, "first")?;
    fs::write(root.join("src"), b"next\n")?;
    commit(root, "next")?;
    let args = ["format-patch", "-1", "--stdout", "--no-signature"];
    let expected = git(root, &args)?;
    let actual = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
        .current_dir(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global"))
        .env_remove("GIT_COMMITTER_NAME")
        .env_remove("GIT_COMMITTER_EMAIL")
        .env_remove("EMAIL")
        .output()?;
    assert!(actual.status.success(), "{actual:?}");
    assert_eq!(actual.stdout, expected.stdout);
    Ok(())
}

#[test]
fn show_selects_ordinary_commits_before_rendering_each_format() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    for value in ["old", "new"] {
        fs::write(root.join("a"), format!("{value}\n"))?;
        fs::write(root.join("b"), format!("second {value}\n"))?;
        commit(root, value)?;
        for flag in ["--cc", "-c"] {
            for mode in ["--name-only", "--stat", "--raw", "-p", "-s"] {
                for path in ["a", "missing"] {
                    same(root, &["show", flag, mode, "HEAD", "--", path])?;
                }
            }
        }
        for mode in ["--stat", "--numstat", "--shortstat", "--raw"] {
            same(root, &["show", "-p", mode, "HEAD"])?;
            same(root, &["show", mode, "-p", "HEAD", "--", "a"])?;
        }
    }
    Ok(())
}

#[test]
fn combined_selection_binary_attributes_and_native_rename_fields() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    merge_fixture(root, "sha1", 2)?;
    let id = object(root, &["rev-parse", "HEAD:nested/resolution"])?;
    let parent = object(root, &["rev-parse", "HEAD^2:nested/resolution"])?;
    for flag in ["--cc", "-c"] {
        for mode in ["--stat", "--numstat"] {
            same(root, &["diff-tree", flag, mode, "HEAD", "--", "one-side"])?;
            same(root, &["show", flag, mode, "HEAD", "--", "one-side"])?;
        }
        for path in ["one-side", "missing", "nested"] {
            same(root, &["show", flag, "-s", "HEAD", "--", path])?;
        }
        for oid in [&id, &parent] {
            for mode in ["-p", "--raw", "--name-status"] {
                same(
                    root,
                    &[
                        "diff-tree",
                        flag,
                        mode,
                        &format!("--find-object={oid}"),
                        "HEAD",
                    ],
                )?;
            }
        }
        same(root, &["diff-tree", flag, "-M", "--numstat", "-z", "HEAD"])?;
    }
    let depth = ["diff-tree", "-c", "--raw", "--max-depth=0", "HEAD"];
    let probe = crate::support::git_command(root).args(depth).output()?;
    if probe.status.success() {
        same(root, &depth)?;
    } else {
        assert!(String::from_utf8_lossy(&probe.stderr).contains("max-depth"));
        eprintln!("Installed Git lacks --max-depth");
    }
    fs::write(root.join(".gitattributes"), "nested/resolution -diff\n")?;
    for args in [
        vec!["show", "--cc", "HEAD"],
        vec!["diff-tree", "-c", "-p", "HEAD"],
    ] {
        same(root, &args)?;
    }
    Ok(())
}

#[test]
fn mail_rename_config_controls_patch_and_cover() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    fs::write(root.join("old"), "unchanged\n")?;
    commit(root, "base")?;
    git(root, &["mv", "old", "new"])?;
    commit(root, "rename")?;
    git(root, &["config", "diff.renames", "false"])?;
    for override_value in [None, Some("diff.renames=false"), Some("diff.renames=true")] {
        let mut args = Vec::new();
        if let Some(setting) = override_value {
            args.extend(["-c", setting]);
        }
        args.extend(["format-patch", "-1", "--stdout", "--no-signature"]);
        same(root, &args)?;
        args.push("--cover-letter");
        let expected = git(root, &args)?;
        let actual = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
            .current_dir(root)
            .args(&args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            .output()?;
        assert!(actual.status.success(), "{actual:?}");
        assert_eq!(
            String::from_utf8(actual.stdout)?,
            String::from_utf8(expected.stdout)?
        );
    }
    Ok(())
}
