//! C Git differential oracles for pathspec globs and magic across commands,
//! hash formats and ref backends. C Git only builds fixtures and supplies
//! expected output; rgit never runs it.
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

/// An empty global configuration. rgit opens `GIT_CONFIG_GLOBAL` through
/// its anchored file layer, which cannot open the Windows `NUL` device, so
/// Windows uses a path that never exists instead (C Git treats a missing
/// global file as empty).
fn null_config() -> std::ffi::OsString {
    if cfg!(windows) {
        std::env::temp_dir()
            .join("rgit-pathspec-magic-absent-global-config")
            .into_os_string()
    } else {
        "/dev/null".into()
    }
}

fn isolate(command: &mut Command) -> &mut Command {
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_config())
        .env("GIT_CONFIG_COUNT", "0")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_LITERAL_PATHSPECS")
        .env_remove("GIT_GLOB_PATHSPECS")
        .env_remove("GIT_NOGLOB_PATHSPECS")
        .env_remove("GIT_ICASE_PATHSPECS")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_DATE", "2026-01-02T00:00:00Z")
}

fn run(program: &str, dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<Output> {
    let mut command = Command::new(program);
    isolate(&mut command).current_dir(dir).args(args);
    for (key, value) in env {
        command.env(key, value);
    }
    crate::support::run_rgit_or_spawn(&mut command, &[])
}

fn git(dir: &Path, args: &[&str]) -> Result<Output> {
    run("git", dir, args, &[])
}

fn rgit(dir: &Path, args: &[&str]) -> Result<Output> {
    run(env!("CARGO_BIN_EXE_rgit"), dir, args, &[])
}

fn git_ok(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = git(dir, args)?;
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Odd names (`*`, `[`) are not portable to Windows filenames.
const PORTABLE: bool = cfg!(not(windows));

const FILES: &[(&str, &str)] = &[
    ("a.txt", "a\n"),
    ("b.c", "b\n"),
    ("dir/x.txt", "x\n"),
    ("dir/file", "file\n"),
    ("dir/sub/y.txt", "y\n"),
    ("dir/sub/z.c", "z\n"),
    ("Dir2/Q.TXT", "q\n"),
];
const ODD_FILES: &[(&str, &str)] = &[("a[b]/k.c", "k\n"), ("star*", "s\n"), ("[x]", "x\n")];

fn write(root: &Path, path: &str, data: &str) -> Result {
    let path = root.join(path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, data)?;
    Ok(())
}

/// Build a fixture with C Git: two commits, then worktree edits, staged
/// edits and untracked files. Deterministic, so two calls produce
/// identical repositories for write comparisons.
fn fixture(root: &Path, hash: &str, backend: &str) -> Result<bool> {
    let init = git(
        root,
        &[
            "init",
            "-q",
            "-b",
            "main",
            &format!("--object-format={hash}"),
            &format!("--ref-format={backend}"),
        ],
    )?;
    if !init.status.success() {
        eprintln!(
            "SKIP {hash}/{backend}: C Git cannot create this format: {}",
            text(&init.stderr)
        );
        return Ok(false);
    }
    git_ok(root, &["config", "core.autocrlf", "false"])?;
    git_ok(root, &["config", "gc.auto", "0"])?;
    for (path, data) in FILES {
        write(root, path, data)?;
    }
    if PORTABLE {
        for (path, data) in ODD_FILES {
            write(root, path, data)?;
        }
    }
    write(
        root,
        ".gitattributes",
        "*.c attr1\ndir/** attr2=v\n*.txt -attr1\n",
    )?;
    git_ok(root, &["add", "."])?;
    git_ok(root, &["commit", "-q", "-m", "base"])?;
    write(root, "dir/sub/z.c", "z\nsecond\n")?;
    write(root, "a.txt", "a\nsecond\n")?;
    git_ok(root, &["commit", "-q", "-am", "second"])?;
    // Worktree state.
    write(root, "a.txt", "a\nsecond\nedit\n")?;
    write(root, "b.c", "b\nstaged\n")?;
    git_ok(root, &["add", "b.c"])?;
    write(root, "dir/sub/z.c", "z\nsecond\nedit\n")?;
    write(root, "dir/x.txt", "x\nstaged\n")?;
    git_ok(root, &["add", "dir/x.txt"])?;
    write(root, "dir/new.c", "new\n")?;
    write(root, "top.c", "top\n")?;
    write(root, "unt/d/u.c", "u\n")?;
    write(root, "unt/d/u.txt", "u\n")?;
    write(root, "n.txt", "staged new\n")?;
    git_ok(root, &["add", "n.txt"])?;
    Ok(true)
}

const FORMATS: [(&str, &str); 4] = [
    ("sha1", "files"),
    ("sha256", "files"),
    ("sha1", "reftable"),
    ("sha256", "reftable"),
];

fn each_format(mut body: impl FnMut(&Path, &str, &str) -> Result) -> Result {
    for (hash, backend) in FORMATS {
        let dir = tempfile::tempdir()?;
        let root = dunce_root(dir.path())?;
        if !fixture(&root, hash, backend)? {
            continue;
        }
        body(&root, hash, backend)?;
    }
    Ok(())
}

fn dunce_root(path: &Path) -> Result<PathBuf> {
    Ok(fs::canonicalize(path)?)
}

/// Compare exit status and stdout; compare stderr too when both fail.
fn compare_in(root: &Path, cwd: &str, args: &[&str], env: &[(&str, &str)]) -> Result {
    let dir = root.join(cwd);
    let expected = run("git", &dir, args, env)?;
    let actual = run(env!("CARGO_BIN_EXE_rgit"), &dir, args, env)?;
    let context = format!("{cwd}: {args:?} {env:?}");
    assert_eq!(
        (actual.status.code(), text(&actual.stdout)),
        (expected.status.code(), text(&expected.stdout)),
        "{context}\nrgit stderr: {}\ngit stderr: {}",
        text(&actual.stderr),
        text(&expected.stderr)
    );
    if !expected.status.success() {
        assert_eq!(text(&actual.stderr), text(&expected.stderr), "{context}");
    }
    Ok(())
}

fn compare(root: &Path, args: &[&str]) -> Result {
    compare_in(root, ".", args, &[])
}

fn specs() -> Vec<Vec<&'static str>> {
    let mut specs = vec![
        vec!["*.c"],
        vec![":(glob)*.c"],
        vec![":(glob)**/*.c"],
        vec![":(glob)dir/*"],
        vec![":(glob)dir/**/z.c"],
        vec!["d*e"],
        vec!["dir/"],
        vec!["dir"],
        vec![":!*.c"],
        vec![":^dir"],
        vec![":(exclude)*.txt", "dir"],
        vec![":/a.txt"],
        vec![":(top)dir/sub"],
        vec![":(icase)dir2"],
        vec![":(icase,glob)*.TXT"],
        vec!["::a.txt"],
        vec![":(attr:attr1)"],
        vec![":(attr:-attr1)"],
        vec![":(attr:!attr1)"],
        vec![":(attr:attr2=v)"],
        vec![":(attr:attr1 attr2=v)"],
        vec![":(exclude,attr:attr1)"],
        vec!["*.c", ":!dir"],
    ];
    if PORTABLE {
        specs.extend([
            vec![":(literal)star*"],
            vec!["star*"],
            vec!["[x]"],
            vec!["a[b]"],
            vec![":(glob)a[b]"],
            vec!["a[b]/*"],
        ]);
    }
    specs
}

#[test]
fn inspection_commands_match_c_git_for_glob_and_magic_pathspecs() -> Result {
    each_format(|root, _, _| {
        for spec in specs() {
            let with = |command: &[&'static str]| {
                let mut args = command.to_vec();
                args.extend(&spec);
                args
            };
            compare(root, &with(&["ls-files", "--"]))?;
            compare(root, &with(&["ls-files", "-o", "--exclude-standard", "--"]))?;
            compare(root, &with(&["status", "--porcelain", "--"]))?;
            compare(root, &with(&["status", "--porcelain", "-uall", "--"]))?;
            compare(root, &with(&["diff", "--name-only", "--"]))?;
            compare(root, &with(&["diff", "--cached", "--name-status", "--"]))?;
            compare(root, &with(&["diff", "--stat", "HEAD", "--"]))?;
            compare(root, &with(&["log", "--format=%s", "--"]))?;
            compare(root, &with(&["log", "--format=%s", "--name-only", "--"]))?;
            if !spec.iter().any(|item| item.contains("attr")) {
                compare(root, &with(&["grep", "-n", "e", "--"]))?;
                compare(root, &with(&["grep", "-n", "--cached", "s", "--"]))?;
            }
        }
        Ok(())
    })
}

#[test]
fn subdirectory_prefixes_stay_literal_and_top_magic_escapes_them() -> Result {
    each_format(|root, _, _| {
        for spec in [
            vec!["*.c"],
            vec![":/*.c"],
            vec![":!*.c"],
            vec![":/!*.c"],
            vec![":(icase)X.TXT", ":(icase)SUB/Y.txt"],
            vec!["../b.c"],
            vec![":(top)Dir2"],
            vec![".."],
            vec![":(glob)**"],
        ] {
            for command in [
                &["ls-files", "--"][..],
                &["diff", "--name-only", "HEAD", "--"],
                &["log", "--format=%s", "--"],
                &["status", "--porcelain", "--"],
                &["grep", "-l", "e", "--"],
            ] {
                let mut args = command.to_vec();
                args.extend(&spec);
                compare_in(root, "dir", &args, &[])?;
            }
        }
        Ok(())
    })
}

#[test]
fn ls_tree_accepts_only_literal_top_and_literal_magic() -> Result {
    each_format(|root, _, _| {
        for spec in [
            &["*.c"][..],
            &[":(top)b.c"],
            &[":(literal)b.c"],
            &["dir"],
            &[":(glob)*.c"],
            &[":(icase)B.C"],
            &[":!*.c"],
            &[":(attr:attr1)"],
        ] {
            let mut args = vec!["ls-tree", "-r", "--name-only", "HEAD", "--"];
            args.extend(spec);
            compare(root, &args)?;
        }
        if PORTABLE {
            compare(
                root,
                &["ls-tree", "-r", "--name-only", "HEAD", "--", "star*"],
            )?;
        }
        compare_in(
            root,
            "dir",
            &["ls-tree", "-r", "--name-only", "HEAD", "--", ":/b.c"],
            &[],
        )
    })
}

#[test]
fn invalid_and_incompatible_magic_is_refused_with_c_git_wording() -> Result {
    each_format(|root, _, _| {
        for spec in [
            ":(foo)a",
            ":( top )a",
            ":(TOP)a",
            ":(top",
            ":(glob,literal)a",
            ":%a",
            ":_a",
            ":(attr:)",
            ":(attr:a,attr:b)",
            ":(attr:a=b=c)",
            ":(attr:!a=b)",
            ":(prefix:x)a",
        ] {
            compare(root, &["ls-files", "--", spec])?;
            compare(root, &["diff", "--name-only", "--", spec])?;
        }
        // Lexical traversal past the worktree root is refused before any read.
        for (cwd, spec) in [(".", "../out"), ("dir", "../../out")] {
            let output = rgit(&root.join(cwd), &["ls-files", "--", spec])?;
            let expected = git(&root.join(cwd), &["ls-files", "--", spec])?;
            assert_eq!(output.status.code(), expected.status.code(), "{spec}");
            assert!(
                text(&output.stderr).contains("is outside repository"),
                "{}",
                text(&output.stderr)
            );
        }
        Ok(())
    })
}

#[test]
fn global_pathspec_environment_settings_match_c_git() -> Result {
    each_format(|root, _, _| {
        let mut cases: Vec<(&str, Vec<&str>)> = vec![
            ("GIT_NOGLOB_PATHSPECS", vec!["*.c", ":(glob)*.c"]),
            ("GIT_GLOB_PATHSPECS", vec!["*.c", "dir/*"]),
            ("GIT_ICASE_PATHSPECS", vec!["A.TXT", "dir2/q.txt"]),
            ("GIT_LITERAL_PATHSPECS", vec![":(glob)*.c", "*.c"]),
        ];
        if PORTABLE {
            cases.push(("GIT_LITERAL_PATHSPECS", vec!["star*"]));
        }
        for (name, spec) in cases {
            let mut args = vec!["ls-files", "--"];
            args.extend(&spec);
            compare_in(root, ".", &args, &[(name, "1")])?;
        }
        for env in [
            &[("GIT_GLOB_PATHSPECS", "1"), ("GIT_NOGLOB_PATHSPECS", "1")][..],
            &[("GIT_LITERAL_PATHSPECS", "1"), ("GIT_ICASE_PATHSPECS", "1")],
        ] {
            compare_in(root, ".", &["ls-files", "--", "a.txt"], env)?;
        }
        Ok(())
    })
}

/// Run one write command in two identical fixtures, then compare the
/// resulting index, worktree status and stash records with C Git.
fn compare_write(hash: &str, backend: &str, cwd: &str, args: &[&str]) -> Result {
    let (left, right) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let (expected_root, actual_root) = (dunce_root(left.path())?, dunce_root(right.path())?);
    if !fixture(&expected_root, hash, backend)? || !fixture(&actual_root, hash, backend)? {
        return Ok(());
    }
    let expected = git(&expected_root.join(cwd), args)?;
    let actual = rgit(&actual_root.join(cwd), args)?;
    let context = format!("{hash}/{backend} {cwd}: {args:?}");
    assert_eq!(
        (actual.status.code(), text(&actual.stdout)),
        (expected.status.code(), text(&expected.stdout)),
        "{context}\nrgit stderr: {}\ngit stderr: {}",
        text(&actual.stderr),
        text(&expected.stderr)
    );
    if !expected.status.success() {
        assert_eq!(text(&actual.stderr), text(&expected.stderr), "{context}");
    }
    for query in [
        &["ls-files", "-s"][..],
        &["status", "--porcelain", "-uall"],
        &["stash", "list"],
    ] {
        assert_eq!(
            text(&git_ok(&actual_root, query)?),
            text(&git_ok(&expected_root, query)?),
            "{context}: {query:?}"
        );
    }
    let stashed = git(
        &expected_root,
        &["rev-parse", "-q", "--verify", "stash@{0}"],
    )?;
    if stashed.status.success() {
        for revision in ["stash@{0}", "stash@{0}^2", "stash@{0}^3"] {
            let tree = |root: &Path| -> Result<String> {
                let output = git(root, &["ls-tree", "-r", revision])?;
                Ok(if output.status.success() {
                    text(&output.stdout)
                } else {
                    String::from("<none>")
                })
            };
            assert_eq!(
                tree(&actual_root)?,
                tree(&expected_root)?,
                "{context}: {revision}"
            );
        }
    }
    for (path, _) in FILES {
        assert_eq!(
            fs::read(actual_root.join(path)).ok(),
            fs::read(expected_root.join(path)).ok(),
            "{context}: {path}"
        );
    }
    Ok(())
}

#[test]
fn staging_and_restoring_with_pathspec_magic_matches_c_git() -> Result {
    for (hash, backend) in FORMATS {
        for (cwd, args) in [
            (".", &["add", "--", "*.c"][..]),
            (".", &["add", "--", ":(glob)*.c"]),
            (".", &["add", "--", "dir", ":!*.c"]),
            (".", &["add", "--", ":(glob)unt/**/*.txt"]),
            (".", &["add", "-u", "--", "*.txt"]),
            ("dir", &["add", "--", "*.c"]),
            ("dir", &["add", "--", ":/*.c"]),
            (".", &["add", "--", "*.zz"]),
            (".", &["rm", "--cached", "--", "*.txt"]),
            (".", &["add", "--", ":(attr:attr1)"]),
            (".", &["rm", "--cached", "--", ":(glob)dir/**/*.c"]),
            (".", &["rm", "-r", "--cached", "--", "dir", ":!dir/sub"]),
            (".", &["rm", "--cached", "--", "*.zz"]),
            (".", &["restore", "--", "*.c"]),
            (".", &["restore", "--staged", "--", ":(glob)**/*.txt"]),
            (".", &["restore", "--", "*.zz"]),
            ("dir", &["restore", "--", ":!*.c"]),
            ("dir", &["add", "--", ":!*.c"]),
            ("dir", &["rm", "-r", "--cached", "--", ":!*.c"]),
            ("dir", &["checkout", "--", ":!*.c"]),
            (".", &["checkout", "--", ":(icase)A.TXT"]),
            (".", &["checkout", "HEAD", "--", "*.c"]),
            (".", &["checkout", "--", "*.zz"]),
        ] {
            compare_write(hash, backend, cwd, args)?;
        }
    }
    Ok(())
}

#[test]
fn partial_stash_push_matches_c_git() -> Result {
    for (hash, backend) in FORMATS {
        for (cwd, args) in [
            (".", &["stash", "push", "--", "*.c"][..]),
            (".", &["stash", "push", "--", ":(glob)dir/**"]),
            (".", &["stash", "push", "--", "a.txt"]),
            (".", &["stash", "push", "-m", "only c", "--", ":!*.txt"]),
            (".", &["stash", "push", "-u", "--", "n*", "top.c"]),
            ("dir", &["stash", "push", "--", "*.c"]),
            (".", &["stash", "push", "--", "Dir2"]),
            (".", &["stash", "push", "--", "nomatch"]),
            (".", &["stash", "push", "--", ":(glob)*.zz", "b.c"]),
            ("dir", &["stash", "push", "--", "nomatch"]),
            ("dir", &["stash", "push", "--", ":!*.c"]),
        ] {
            compare_write(hash, backend, cwd, args)?;
        }
    }
    Ok(())
}

fn porcelain(root: &Path) -> Result<String> {
    Ok(text(&git_ok(root, &["status", "--porcelain", "-uall"])?))
}

fn file(root: &Path, path: &str) -> Option<Vec<u8>> {
    fs::read(root.join(path)).ok()
}

/// ADR-0003 recovery for the partial `stash push -- <pathspec>` workflow: an
/// injected failure before the stash is saved changes nothing; after saving,
/// the stash entry is the one C Git would have written (an independent
/// oracle from a twin fixture) and non-selected paths keep their edits
/// whatever cut was hit; a crash leaves its locks for the operator.
#[test]
fn partial_stash_failpoints_recover_with_independent_oracle() -> Result {
    let args = ["stash", "push", "--", "*.c"];
    for (hash, backend) in FORMATS {
        let oracle_dir = tempfile::tempdir()?;
        let oracle = dunce_root(oracle_dir.path())?;
        if !fixture(&oracle, hash, backend)? {
            continue;
        }
        git_ok(&oracle, &args)?;
        let saved_trees = |root: &Path| -> Result<Vec<String>> {
            ["stash@{0}", "stash@{0}^2"]
                .iter()
                .map(|revision| Ok(text(&git_ok(root, &["ls-tree", "-r", revision])?)))
                .collect()
        };
        let expected_trees = saved_trees(&oracle)?;
        for (cut, saved, cleaned) in [
            ("stash.before-save", false, false),
            ("stash.after-save", true, false),
            ("stash.after-worktree", true, true),
        ] {
            let dir = tempfile::tempdir()?;
            let root = dunce_root(dir.path())?;
            fixture(&root, hash, backend)?;
            let before = porcelain(&root)?;
            let index_before = git_ok(&root, &["ls-files", "-s"])?;
            let output = run(
                env!("CARGO_BIN_EXE_rgit"),
                &root,
                &args,
                &[("RGIT_FAILPOINT", &format!("{cut}:error"))],
            )?;
            let context = format!("{hash}/{backend} {cut}");
            assert_eq!(output.status.code(), Some(128), "{context}: {output:?}");
            assert!(text(&output.stderr).contains(cut), "{context}");
            let listed = git_ok(&root, &["stash", "list"])?;
            assert_eq!(!listed.is_empty(), saved, "{context}");
            if saved {
                assert_eq!(saved_trees(&root)?, expected_trees, "{context}");
            }
            // The index is published last, so it never changes here.
            assert_eq!(
                git_ok(&root, &["ls-files", "-s"])?,
                index_before,
                "{context}"
            );
            // Non-selected paths keep their unstaged edits at every cut.
            assert_eq!(file(&root, "a.txt"), Some(b"a\nsecond\nedit\n".to_vec()));
            assert_eq!(file(&root, "dir/x.txt"), Some(b"x\nstaged\n".to_vec()));
            let z = file(&root, "dir/sub/z.c");
            if cleaned {
                assert_eq!(z, Some(b"z\nsecond\n".to_vec()), "{context}");
                assert_eq!(file(&root, "top.c"), Some(b"top\n".to_vec()), "{context}");
            } else {
                assert_eq!(porcelain(&root)?, before, "{context}");
                assert_eq!(z, Some(b"z\nsecond\nedit\n".to_vec()), "{context}");
            }
            for lock in ["index.lock", "HEAD.lock", "refs/stash.lock"] {
                assert!(!root.join(".git").join(lock).exists(), "{context}: {lock}");
            }
            git_ok(&root, &["fsck", "--strict"])?;
        }

        // A simulated crash before saving keeps every lock for the operator
        // and changes no reference, index or worktree byte.
        let dir = tempfile::tempdir()?;
        let root = dunce_root(dir.path())?;
        fixture(&root, hash, backend)?;
        let before = porcelain(&root)?;
        let output = run(
            env!("CARGO_BIN_EXE_rgit"),
            &root,
            &args,
            &[("RGIT_FAILPOINT", "stash.before-save")],
        )?;
        assert!(!output.status.success(), "{hash}/{backend} crash");
        assert!(root.join(".git/index.lock").exists(), "{hash}/{backend}");
        let retry = rgit(&root, &args)?;
        assert!(!retry.status.success(), "a held lock must refuse the retry");
        // Operator recovery after confirming the writer exited.
        let removed = remove_locks(&root.join(".git"))?;
        assert!(removed >= 2, "{hash}/{backend}: {removed} locks");
        assert_eq!(porcelain(&root)?, before, "{hash}/{backend} crash");
        assert!(git_ok(&root, &["stash", "list"])?.is_empty());
        let retry = rgit(&root, &args)?;
        assert!(retry.status.success(), "{}", text(&retry.stderr));
        assert_eq!(
            saved_trees(&root)?,
            expected_trees,
            "{hash}/{backend} retry"
        );
        git_ok(&root, &["fsck", "--strict"])?;
    }
    Ok(())
}

fn remove_locks(dir: &Path) -> Result<usize> {
    let mut removed = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            if path.file_name().is_some_and(|name| name != "objects") {
                removed += remove_locks(&path)?;
            }
        } else if path.extension().is_some_and(|ext| ext == "lock") {
            fs::remove_file(path)?;
            removed += 1;
        }
    }
    Ok(removed)
}
