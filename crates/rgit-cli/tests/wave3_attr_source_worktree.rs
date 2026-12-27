//! C Git is the oracle for clean conversion before worktree diffing (PWR-1008).
use crate::support::{Result, git, git_command, in_process};
use std::{fs, path::Path, process::Command};

fn compare(root: &Path, args: &[&str], env: Option<&str>, code: i32) -> Result<Vec<u8>> {
    let mut reference = git_command(root);
    let mut actual = Command::new(env!("CARGO_BIN_EXE_rgit"));
    actual
        .arg("-C")
        .arg(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT");
    for command in [&mut reference, &mut actual] {
        command
            .args(args)
            .env_remove("GIT_ATTR_SOURCE")
            .env("LC_ALL", "C");
        if let Some(value) = env {
            command.env("GIT_ATTR_SOURCE", value);
        }
    }
    let expected = reference.output()?;
    // Exercise the real environment boundary for GIT_ATTR_SOURCE too.
    let output = if env.is_some() {
        actual.output()?
    } else {
        in_process(&actual, &[])?
    };
    let label = format!("{args:?} GIT_ATTR_SOURCE={env:?}");
    assert_eq!(
        expected.status.code(),
        Some(code),
        "git {label}: {expected:?}"
    );
    assert_eq!(output.status.code(), Some(code), "rgit {label}: {output:?}");
    assert_eq!(
        output.stdout, expected.stdout,
        "{label}: {output:?} vs {expected:?}"
    );
    if code == 0 {
        assert_eq!(output.stderr, expected.stderr, "{label}");
    } else {
        assert!(!output.stderr.is_empty(), "{label}");
    }
    Ok(output.stdout)
}

#[test]
fn worktree_conversion_sources_match_git() -> Result {
    for (hash, refs) in [("sha1", "files"), ("sha256", "reftable")] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &[
                "init",
                "-q",
                "-b",
                "main",
                "--object-format",
                hash,
                &format!("--ref-format={refs}"),
            ],
        )?;
        git(root, &["config", "core.autocrlf", "false"])?;
        git(root, &["config", "core.safecrlf", "false"])?;
        fs::create_dir(root.join("sub"))?;
        fs::write(
            root.join(".gitattributes"),
            b"[attr]canonical text ident\nplain text\nlf eol=lf\nwin eol=crlf\n\
              legacy crlf\nid ident\nsub/* -text -ident\nwide working-tree-encoding=UTF-16LE\n",
        )?;
        fs::write(root.join("sub/.gitattributes"), b"nested canonical\n")?;
        let paths = ["plain", "lf", "win", "legacy", "id", "sub/nested", "wide"];
        for path in paths {
            let data: &[u8] = match path {
                "wide" => b"o\0l\0d\0\n\0",
                "id" | "sub/nested" => b"old\n$Id$\n",
                _ => b"old\n",
            };
            fs::write(root.join(path), data)?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "selected rules"])?;
        // Neither the working copy nor the index supplies the selected rules.
        fs::write(root.join(".gitattributes"), b"* -text -ident\n")?;
        fs::write(root.join("sub/.gitattributes"), b"nested -text -ident\n")?;
        git(root, &["add", ".gitattributes", "sub/.gitattributes"])?;
        for path in paths {
            let data: &[u8] = match path {
                "wide" => b"n\0e\0w\0\n\0",
                "id" => b"new\n$Id: expanded $\n",
                "sub/nested" => b"new\r\n$Id: expanded $\r\n",
                _ => b"new\r\n",
            };
            fs::write(root.join(path), data)?;
        }
        for endpoint in [None, Some("HEAD")] {
            let run = |prefix: &[&str], env| {
                let mut args = prefix.to_vec();
                args.push("diff");
                args.extend(endpoint);
                args.push("--");
                args.extend(paths);
                compare(root, &args, env, 0)
            };
            let baseline = run(&[], None)?;
            assert!(baseline.contains(&b'\r'));
            let selected = run(&["--attr-source=HEAD"], Some("missing"))?;
            let patch = std::str::from_utf8(&selected)?;
            assert_eq!(patch.matches("+new\n").count(), paths.len(), "{patch}");
            assert!(
                !patch.contains('\r') && !patch.contains("expanded"),
                "{patch}"
            );
            assert_eq!(run(&["-c", "attr.tree=missing"], Some("HEAD"))?, selected);
            assert_eq!(run(&["-c", "attr.tree=HEAD"], None)?, selected);
            assert_eq!(run(&["-c", "attr.tree=missing"], None)?, baseline);
        }
    }
    Ok(())
}

#[test]
fn worktree_conversion_precedence_and_fallback_match_git() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    git(root, &["config", "core.safecrlf", "false"])?;
    fs::write(root.join(".gitattributes"), b"tree -text\ninfo -text\n")?;
    for path in ["tree", "info", "defaults"] {
        fs::write(root.join(path), b"old\n")?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "rules"])?;
    fs::write(root.join(".gitattributes"), b"* -text\n")?;
    fs::write(root.join(".git/info/attributes"), b"info text\n")?;
    fs::write(root.join("default.rules"), b"* text\n")?;
    git(root, &["config", "core.attributesFile", "default.rules"])?;
    for path in ["tree", "info", "defaults"] {
        fs::write(root.join(path), b"old\r\n")?;
    }
    let file = git(root, &["rev-parse", "HEAD:tree"])?;
    let blob = std::str::from_utf8(&file.stdout)?.trim();
    let run = |prefix: &[&str], env, code| {
        let mut args = prefix.to_vec();
        args.extend(["diff", "--name-only", "--", "tree", "info", "defaults"]);
        compare(root, &args, env, code)
    };
    assert_eq!(run(&["--attr-source=HEAD"], None, 0)?, b"tree\n");
    assert_eq!(
        run(&["-c", "attr.tree=missing"], None, 0)?,
        b"defaults\ntree\n"
    );
    assert!(run(&["--attr-source", blob], None, 0)?.is_empty());
    assert!(run(&["-c", &format!("attr.tree={blob}")], None, 0)?.is_empty());
    assert!(run(&["--attr-source=missing"], Some("HEAD"), 128)?.is_empty());
    assert!(run(&["-c", "attr.tree=HEAD"], Some("missing"), 128)?.is_empty());
    // The index supplies a missing worktree file only if selection falls back.
    fs::remove_file(root.join(".gitattributes"))?;
    assert_eq!(run(&["-c", "attr.tree=missing"], None, 0)?, b"tree\n");
    assert!(run(&["--attr-source", blob], None, 0)?.is_empty());
    assert_eq!(
        run(
            &["-c", "core.attributesFile=", "--attr-source=HEAD"],
            None,
            0
        )?,
        b"defaults\ntree\n"
    );
    compare(
        root,
        &["--attr-source=missing", "diff", "--", "absent"],
        None,
        0,
    )?;
    Ok(())
}

#[test]
fn selected_filter_fails_closed_only_for_matching_files() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    fs::write(root.join(".gitattributes"), b"a filter=required\n")?;
    fs::write(root.join("a"), b"old\n")?;
    fs::write(root.join("b"), b"old\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "filter rules"])?;
    fs::write(root.join(".gitattributes"), b"b filter=required\n")?;
    fs::write(root.join("a"), b"modified\n")?;
    fs::write(root.join("b"), b"modified\n")?;
    // Missing required clean command fails without executing any helper.
    git(root, &["config", "filter.required.required", "true"])?;
    for (prefix, env) in [
        (&["--attr-source=HEAD"][..], None),
        (&[][..], Some("HEAD")),
        (&["-c", "attr.tree=HEAD"][..], None),
    ] {
        for (path, code) in [("a", 128), ("b", 0)] {
            let mut args = prefix.to_vec();
            args.extend(["diff", "HEAD", "--", path]);
            let patch = compare(root, &args, env, code)?;
            assert_eq!(patch.is_empty(), code == 128);
        }
    }
    Ok(())
}

#[test]
fn normalized_clean_diff_retains_line_ending_warning() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    fs::write(root.join(".gitattributes"), b"*.txt text\n")?;
    fs::write(root.join("x.txt"), b"hello\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "rules"])?;
    fs::write(root.join(".gitattributes"), b"*.txt -text\n")?;
    for source in ["--attr-source=HEAD", "--attr-source=HEAD^{tree}"] {
        fs::write(root.join("x.txt"), b"hello\r\n")?;
        assert!(compare(root, &[source, "diff", "--", "x.txt"], None, 0)?.is_empty());
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn selected_tree_survives_local_rule_swap_and_retry_after_read_fault() -> Result {
    use crate::lifecycle_support::crash::{Paused, expect_injected};
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    git(root, &["config", "core.safecrlf", "false"])?;
    let rules = root.join(".gitattributes");
    let file = root.join("x.txt");
    fs::write(&rules, b"*.txt text eol=lf\n")?;
    fs::write(&file, b"base\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "rules"])?;
    let index = fs::read(root.join(".git/index"))?;
    let args = ["--attr-source=HEAD", "diff", "--", "x.txt"];
    let command = || {
        let mut c = Command::new(env!("CARGO_BIN_EXE_rgit"));
        c.current_dir(root)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global"));
        c
    };
    for (i, point) in ["inspect.before-info-read", "inspect.before-leaf-open"]
        .into_iter()
        .enumerate()
    {
        let bytes = format!("edit {i}\r\n");
        fs::write(&file, &bytes)?;
        let expected = git_command(root)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args(args)
            .output()?;
        assert!(expected.status.success() && !expected.stdout.contains(&b'\r'));
        let failed = command()
            .env("RGIT_FAILPOINT", format!("{point}:error"))
            .output()?;
        expect_injected(&failed, point)?;
        assert!(failed.stdout.is_empty());
        let waiting = Paused::spawn(&mut command(), point)?;
        fs::write(&rules, b"*.txt -text\n")?;
        let local = git(root, &["diff", "--", "x.txt"])?;
        assert!(local.stdout.contains(&b'\r'));
        let resumed = waiting.release()?;
        assert!(resumed.status.success(), "{resumed:?}");
        assert_eq!(resumed.stdout, expected.stdout, "{point}");
        assert_eq!(compare(root, &args, None, 0)?, expected.stdout);
        assert_eq!(fs::read(&file)?, bytes.as_bytes());
        assert_eq!(fs::read(root.join(".git/index"))?, index);
        fs::write(&rules, b"*.txt text eol=lf\n")?;
    }
    Ok(())
}
