//! Differential parity for `config` queries and typed values, `branch`
//! copy/rename/description, `worktree add --orphan/--lock` and
//! `worktree prune --expire`, and `diff --check`/`--color-moved` (PWR-508).
//!
//! C Git builds every fixture and is the comparison implementation and
//! independent reader; rgit never invokes it at runtime. Every fixture runs
//! under SHA-1 and SHA-256 with files and reftable refs.

use std::error::Error;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

const MATRIX: [(&str, &str); 4] = [
    ("sha1", "files"),
    ("sha1", "reftable"),
    ("sha256", "files"),
    ("sha256", "reftable"),
];

fn isolate(command: &mut Command) {
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env(
            "HOME",
            if cfg!(windows) {
                "C:/pwr508"
            } else {
                "/home/pwr508"
            },
        )
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_EDITOR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "@1767225600 +0000")
        .env("GIT_COMMITTER_DATE", "@1767225600 +0000");
}

fn git_command(root: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(root);
    isolate(&mut command);
    command
}

fn git(root: &Path, args: &[&str]) -> Result<Output> {
    let output = git_command(root).args(args).output()?;
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn git_text(root: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(git(root, args)?.stdout)?)
}

fn rgit_command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command.arg("-C").arg(root);
    isolate(&mut command);
    command
}

fn rgit(root: &Path, args: &[&str]) -> Result<Output> {
    Ok(rgit_command(root).args(args).output()?)
}

fn rgit_ok(root: &Path, args: &[&str]) -> Result<Output> {
    let output = rgit(root, args)?;
    assert!(
        output.status.success(),
        "rgit {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

/// Compare stdout and exit status; a success must be silent on stderr.
fn same(root: &Path, args: &[&str]) -> Result {
    let expected = git_command(root).args(args).output()?;
    let actual = rgit(root, args)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?} in {}: rgit stderr {} / git stderr {}",
        root.display(),
        String::from_utf8_lossy(&actual.stderr),
        String::from_utf8_lossy(&expected.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&actual.stdout),
        String::from_utf8_lossy(&expected.stdout),
        "{args:?} in {}",
        root.display()
    );
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    if expected.status.success() {
        assert!(
            actual.stderr.is_empty(),
            "{args:?}: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
    }
    Ok(())
}

/// Compare exit status and stderr for commands that report on stderr.
fn same_stderr(root: &Path, args: &[&str]) -> Result {
    let expected = git_command(root).args(args).output()?;
    let actual = rgit(root, args)?;
    assert_eq!(actual.status.code(), expected.status.code(), "{args:?}");
    assert_eq!(
        String::from_utf8_lossy(&[actual.stdout, actual.stderr].concat()),
        String::from_utf8_lossy(&[expected.stdout, expected.stderr].concat()),
        "{args:?} in {}",
        root.display()
    );
    Ok(())
}

/// Compare only exit status (diagnostic wording may differ).
fn same_status(root: &Path, args: &[&str]) -> Result {
    let expected = git_command(root).args(args).output()?;
    let actual = rgit(root, args)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?}: rgit stderr {} / git stderr {}",
        String::from_utf8_lossy(&actual.stderr),
        String::from_utf8_lossy(&expected.stderr)
    );
    Ok(())
}

fn init(root: &Path, hash: &str, backend: &str) -> Result<bool> {
    let output = git_command(root)
        .args([
            "init",
            "-q",
            "-b",
            "main",
            &format!("--object-format={hash}"),
            &format!("--ref-format={backend}"),
            ".",
        ])
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if backend == "reftable" && stderr.contains("ref-format") {
            eprintln!("SKIP {hash}/{backend}: C Git lacks reftable support");
            return Ok(false);
        }
        return Err(format!("git init: {stderr}").into());
    }
    Ok(true)
}

/// A repository with two commits on `main`, a `topic` branch, branch
/// configuration and a tracked file named `mapped`.
fn history(root: &Path, hash: &str, backend: &str) -> Result<bool> {
    if !init(root, hash, backend)? {
        return Ok(false);
    }
    fs::write(root.join("mapped"), b"mapped bytes\n")?;
    git(root, &["add", "mapped"])?;
    git(root, &["commit", "-qm", "one"])?;
    git(root, &["branch", "topic"])?;
    fs::write(root.join("mapped"), b"mapped bytes two\n")?;
    git(root, &["commit", "-qam", "two"])?;
    git(root, &["config", "branch.main.description", "main desc"])?;
    git(root, &["config", "branch.main.remote", "origin"])?;
    git(root, &["config", "branch.main.merge", "refs/heads/main"])?;
    git(root, &["config", "branch.topic.description", "topic desc"])?;
    Ok(true)
}

fn refs(root: &Path) -> Result<String> {
    git_text(
        root,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads",
        ],
    )
}

fn reflog(root: &Path, name: &str) -> Result<String> {
    let output = git_command(root)
        .args(["reflog", "show", "--format=%H %gs", name, "--"])
        .output()?;
    Ok(if output.status.success() {
        String::from_utf8(output.stdout)?
    } else {
        "<missing>".into()
    })
}

fn branch_config(root: &Path) -> Result<String> {
    let output = git_command(root)
        .args(["config", "--local", "--get-regexp", "^branch\\."])
        .output()?;
    Ok(String::from_utf8(output.stdout)?)
}

fn snapshot(root: &Path, names: &[&str]) -> Result<String> {
    let mut text = refs(root)?;
    text.push_str(&git_text(root, &["symbolic-ref", "HEAD"])?);
    for name in names {
        text.push_str(&format!("== {name}\n{}", reflog(root, name)?));
    }
    text.push_str(&branch_config(root)?);
    Ok(text)
}

// ---------------------------------------------------------------- config

fn config_fixture(root: &Path, hash: &str, backend: &str) -> Result<bool> {
    if !init(root, hash, backend)? {
        return Ok(false);
    }
    let mut config = fs::read_to_string(root.join(".git/config"))?;
    config.push_str(
        "[t]\n\ta = yes\n\tb = 0\n\tc = 10k\n\td\n\te = ~/foo\n\tf = red bold\n\th = 1g\n\
         \ti = maybe\n\tj = -3\n\tk = never\n\tm =\n\tn = 0x10\n\to = 010\n\
         [sub \"MiXed\"]\n\tkey = v1\n\
         [http]\n\tsslVerify = true\n\
         [http \"https://example.com\"]\n\tsslVerify = false\n\tcookieFile = /a\n\
         [http \"https://*.example.com/foo\"]\n\tcookieFile = /b\n\
         [http \"https://user@example.com/foo/bar\"]\n\tcookieFile = /c\n\
         [http \"https://example.com/foo\"]\n\textraHeader = one\n\textraHeader = two\n\
         [x \"https://*.example.com/foo/bar\"]\n\tk = wildlong\n\
         [x \"https://a.example.com\"]\n\tk = exactshort\n\
         [x \"https://u@a.example.com/p\"]\n\tc = user\n\
         [x \"https://a.example.com/p\"]\n\tc = nouser\n\
         [x \"https://a.example.com/p/\"]\n\tg = slash\n\
         [x \"https://a.example.com/fo\"]\n\ts = noboundary\n\
         [x]\n\tf = base\n\
         [x \"https://a.example.com:8443/\"]\n\tp = port\n\
         [include]\n\tpath = extra.inc\n",
    );
    fs::write(root.join(".git/config"), config)?;
    fs::write(root.join(".git/extra.inc"), "[inc]\n\tluded = yes\n")?;
    fs::write(root.join("extra.cfg"), "[f]\n\tx = 1\n\ty = on\n")?;
    fs::write(root.join("blobcfg"), "[b]\n\tz = 9\n\tflag\n")?;
    git(root, &["add", "blobcfg"])?;
    git(root, &["commit", "-qm", "blob config"])?;
    Ok(true)
}

#[test]
fn config_queries_types_and_url_matching_match_c_git() -> Result {
    for (hash, backend) in MATRIX {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        if !config_fixture(root, hash, backend)? {
            continue;
        }
        let cases: &[&[&str]] = &[
            &["config", "--get-regexp", "^t\\.[a-d]"],
            &["config", "--get-regexp", "^t\\.", "^(yes|0)$"],
            &["config", "--get-regexp", "^t\\.", "!^yes"],
            &["config", "--name-only", "--get-regexp", "^t\\.[ab]"],
            &["config", "-z", "--get-regexp", "^t\\.[a-d]"],
            &["config", "--null", "--name-only", "--get-regexp", "^t\\."],
            &["config", "--show-origin", "--get-regexp", "^inc\\."],
            &[
                "config",
                "--show-scope",
                "--show-origin",
                "--get-regexp",
                "^t\\.a",
            ],
            &["config", "--get-regexp", "T\\.A"],
            &["config", "--get-regexp", "sub\\.MiXed\\.KEY"],
            &["config", "--get-regexp", "sub\\.MiXed"],
            &["config", "--get-regexp", "MiXed"],
            &["config", "--get-regexp", "nomatch"],
            &["config", "--get-regexp", "["],
            &["config", "--get-regexp", "^t\\.a", "["],
            &["config", "--name-only", "--list"],
            &["config", "-z", "--list"],
            &[
                "config",
                "--show-scope",
                "--show-origin",
                "-z",
                "--get",
                "t.a",
            ],
            &["config", "--get", "t.d"],
            &[
                "config",
                "--get-all",
                "http.https://example.com/foo.extraheader",
            ],
            &[
                "config",
                "--get",
                "http.https://example.com/foo.extraheader",
                "^o",
            ],
            &["config", "--default", "dflt", "--get", "t.zz"],
            &["config", "--type=int", "--default", "2k", "--get", "t.zz"],
            &["config", "--default", "x", "--get-all", "t.zz"],
            &["config", "--default", "x", "--list"],
            &["config", "--name-only", "--get", "t.a"],
            &["config", "--file", "extra.cfg", "--list"],
            &[
                "config",
                "-f",
                "extra.cfg",
                "--show-origin",
                "--show-scope",
                "--list",
            ],
            &["config", "--file", "extra.cfg", "--type=bool", "f.y"],
            &[
                "config",
                "--blob",
                "HEAD:blobcfg",
                "--show-origin",
                "--show-scope",
                "--list",
            ],
            &["config", "--blob", "HEAD:blobcfg", "--type=bool", "b.flag"],
            &["config", "--local", "--show-scope", "--get", "t.a"],
            &["config", "--bool", "t.a"],
            &["config", "--int", "t.c"],
            &["config", "--bool-or-int", "t.c"],
            #[cfg(unix)]
            &["config", "--path", "t.e"],
        ];
        for args in cases {
            same(root, args)?;
        }
        for key in [
            "t.a", "t.b", "t.c", "t.d", "t.e", "t.f", "t.h", "t.i", "t.j", "t.k", "t.m", "t.n",
            "t.o",
        ] {
            // `~/` expansion is covered on Unix, where HOME is a native path.
            let kinds: &[&str] = if cfg!(windows) {
                &["bool", "int", "bool-or-int", "color"]
            } else {
                &["bool", "int", "bool-or-int", "path", "color"]
            };
            for kind in kinds {
                let ty = format!("--type={kind}");
                let args = ["config", ty.as_str(), "--get", key];
                let expected = git_command(root).args(args).output()?;
                if expected.status.success() {
                    same(root, &args)?;
                } else {
                    same_status(root, &args)?;
                }
            }
        }
        same(root, &["config", "--type=expiry-date", "--get", "t.k"])?;
        for color in [
            "red bold",
            "0",
            "8",
            "196",
            "#ff0000",
            "#AbC",
            "red blue",
            "normal red",
            "reset",
            "reset red",
            "nobold",
            "no-ul",
            "ul bold",
            "red bold ul nobold",
            "default default",
            "brightblue brightred",
            "Red",
            "normal",
        ] {
            let pair = format!("t.z={color}");
            same(root, &["-c", &pair, "config", "--type=color", "t.z"])?;
        }
        for bad in ["BOLD", "256", "red blue green"] {
            let pair = format!("t.z={bad}");
            same_status(root, &["-c", &pair, "config", "--type=color", "t.z"])?;
        }
        for (value, expected) in [
            ("1700000000", "1700000000\n"),
            ("never", "0\n"),
            ("now", "18446744073709551615\n"),
        ] {
            let pair = format!("t.z={value}");
            let args = ["-c", pair.as_str(), "config", "--type=expiry-date", "t.z"];
            same(root, &args)?;
            assert_eq!(rgit_ok(root, &args)?.stdout, expected.as_bytes());
        }
        for url in [
            "https://example.com",
            "https://example.com/foo/bar/baz",
            "https://user@example.com/foo/bar",
            "https://a.example.com/foo/x",
            "https://other.com",
            "http://example.com",
            "https://EXAMPLE.com:443/foo/",
            "https://a.example.com/foo/bar/baz",
            "https://u@a.example.com/p",
            "https://a.example.com/p/",
            "https://a.example.com/a/../p",
            "https://a.example.com/%70",
            "https://a.example.com/foo",
            "https://a.example.com:8443/foo",
        ] {
            same(root, &["config", "--get-urlmatch", "http", url])?;
            same(root, &["config", "--get-urlmatch", "x", url])?;
            same(root, &["config", "--get-urlmatch", "http.cookieFile", url])?;
            same(root, &["config", "-z", "--get-urlmatch", "http", url])?;
            same(
                root,
                &[
                    "config",
                    "--type=bool",
                    "--get-urlmatch",
                    "http.sslverify",
                    url,
                ],
            )?;
        }
        same_status(root, &["config", "--get-urlmatch", "x", "not-a-url"])?;
        same_status(
            root,
            &[
                "config",
                "--show-origin",
                "--get-urlmatch",
                "http",
                "https://example.com",
            ],
        )?;
    }
    Ok(())
}

#[test]
fn config_typed_and_file_writes_match_c_git() -> Result {
    for (hash, backend) in MATRIX {
        let ours = tempfile::tempdir()?;
        let theirs = tempfile::tempdir()?;
        if !init(ours.path(), hash, backend)? || !init(theirs.path(), hash, backend)? {
            continue;
        }
        let writes: &[&[&str]] = &[
            &["config", "--type=bool", "w.flag", "yes"],
            &["config", "--bool", "w.off", "OFF"],
            &["config", "--type=int", "w.size", "4k"],
            &["config", "--type=bool-or-int", "w.mixed", "0x10"],
            &["config", "--type=path", "w.path", "~/dir"],
            &["config", "--file", "side.cfg", "s.k", "v"],
            &["config", "-f", "side.cfg", "--type=bool", "s.b", "on"],
        ];
        for args in writes {
            git(theirs.path(), args)?;
            rgit_ok(ours.path(), args)?;
        }
        for root in [ours.path(), theirs.path()] {
            assert!(root.join("side.cfg").exists());
        }
        assert_eq!(
            git_text(ours.path(), &["config", "--local", "--get-regexp", "^w\\."])?,
            git_text(
                theirs.path(),
                &["config", "--local", "--get-regexp", "^w\\."]
            )?,
            "{hash}/{backend}"
        );
        assert_eq!(
            git_text(ours.path(), &["config", "-f", "side.cfg", "--list"])?,
            git_text(theirs.path(), &["config", "-f", "side.cfg", "--list"])?,
        );
        same_status(ours.path(), &["config", "--type=int", "w.bad", "nope"])?;
        same_status(ours.path(), &["config", "--blob", "HEAD:x", "a.b", "c"])?;
    }
    Ok(())
}

// ---------------------------------------------------------------- branch

#[test]
fn branch_copy_and_rename_carry_reflog_and_config_like_c_git() -> Result {
    for (hash, backend) in MATRIX {
        let ours = tempfile::tempdir()?;
        let theirs = tempfile::tempdir()?;
        if !history(ours.path(), hash, backend)? || !history(theirs.path(), hash, backend)? {
            continue;
        }
        let steps: &[(&[&str], &[&str])] = &[
            (&["branch", "-c", "main", "copy"], &["copy", "main"]),
            (&["branch", "--copy", "topic", "topic2"], &["topic2"]),
            (&["branch", "-c", "solo"], &["solo", "HEAD"]),
            (&["branch", "-C", "topic", "copy"], &["copy"]),
            (&["branch", "-m", "topic2", "moved"], &["moved"]),
            (&["branch", "-M", "moved", "solo"], &["solo"]),
            (&["branch", "-m", "renamed"], &["renamed", "HEAD"]),
            (&["branch", "-c", "deep/er"], &["deep/er"]),
        ];
        for (args, logs) in steps {
            git(theirs.path(), args)?;
            rgit_ok(ours.path(), args)?;
            assert_eq!(
                snapshot(ours.path(), logs)?,
                snapshot(theirs.path(), logs)?,
                "{hash}/{backend} after {args:?}"
            );
        }
        for args in [
            &["branch", "-c", "renamed", "copy"][..],
            &["branch", "-c", "nonexist", "x"],
            &["branch", "-m", "nonexist", "y"],
            &["branch", "-C", "copy", "renamed"],
            &["branch", "-M", "copy", "renamed"],
        ] {
            same_status(ours.path(), args)?;
            assert_eq!(
                snapshot(ours.path(), &["copy", "renamed"])?,
                snapshot(theirs.path(), &["copy", "renamed"])?,
                "{hash}/{backend} after refused {args:?}"
            );
        }
        git(ours.path(), &["fsck", "--strict"])?;
        git(ours.path(), &["refs", "verify"]).ok();
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn branch_edit_description_uses_the_editor_like_c_git() -> Result {
    use std::os::unix::fs::PermissionsExt;
    for (hash, backend) in MATRIX {
        let ours = tempfile::tempdir()?;
        let theirs = tempfile::tempdir()?;
        let tools = tempfile::tempdir()?;
        if !history(ours.path(), hash, backend)? || !history(theirs.path(), hash, backend)? {
            continue;
        }
        let editor = tools.path().join("editor");
        fs::write(
            &editor,
            "#!/bin/sh\ncat \"$1\" >> \"$SEEN\"\nprintf '\\n  Line one  \\n\\n\\n# comment\\nline two\\n\\n' > \"$1\"\n",
        )?;
        fs::set_permissions(&editor, fs::Permissions::from_mode(0o755))?;
        let clear = tools.path().join("clear");
        fs::write(&clear, "#!/bin/sh\nprintf '# only a comment\\n' > \"$1\"\n")?;
        fs::set_permissions(&clear, fs::Permissions::from_mode(0o755))?;
        let editor = editor.to_str().ok_or("editor path")?;
        let clear = clear.to_str().ok_or("clear path")?;
        for (tool, args) in [
            (editor, &["branch", "--edit-description"][..]),
            (editor, &["branch", "--edit-description", "topic"]),
            (clear, &["branch", "--edit-description", "topic"]),
        ] {
            let expected = git_command(theirs.path())
                .env("GIT_EDITOR", tool)
                .env("SEEN", tools.path().join("theirs.seen"))
                .args(args)
                .output()?;
            let actual = rgit_command(ours.path())
                .env("GIT_EDITOR", tool)
                .env("SEEN", tools.path().join("ours.seen"))
                .args(args)
                .output()?;
            assert_eq!(
                actual.status.code(),
                expected.status.code(),
                "{args:?}: {}",
                String::from_utf8_lossy(&actual.stderr)
            );
            assert_eq!(branch_config(ours.path())?, branch_config(theirs.path())?);
        }
        assert_eq!(
            String::from_utf8(fs::read(tools.path().join("ours.seen"))?)?,
            String::from_utf8(fs::read(tools.path().join("theirs.seen"))?)?,
            "{hash}/{backend}"
        );
        let missing = ["branch", "--edit-description", "nope"];
        let expected = git_command(theirs.path())
            .env("GIT_EDITOR", "true")
            .args(missing)
            .output()?;
        let actual = rgit_command(ours.path())
            .env("GIT_EDITOR", "true")
            .args(missing)
            .output()?;
        assert_eq!(actual.status.code(), expected.status.code());
    }
    Ok(())
}

fn locks(root: &Path) -> Result<Vec<String>> {
    let mut found = Vec::new();
    let mut stack = vec![root.join(".git")];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "lock") {
                found.push(path.strip_prefix(root)?.display().to_string());
            }
        }
    }
    found.sort();
    Ok(found)
}

fn clear_locks(root: &Path) -> Result {
    for lock in locks(root)? {
        fs::remove_file(root.join(lock))?;
    }
    Ok(())
}

#[test]
fn branch_copy_failpoints_leave_the_old_state_and_recover() -> Result {
    for (hash, backend) in MATRIX {
        let point = if backend == "files" {
            "branch.copy-before-publish"
        } else {
            "branch.reftable-before-publish"
        };
        for name in [point, "config.before-publish"] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            if !history(root, hash, backend)? {
                continue;
            }
            let before = snapshot(root, &["main", "copy"])?;
            let crashed = rgit_command(root)
                .env("RGIT_FAILPOINT", name)
                .args(["branch", "-c", "main", "copy"])
                .output()?;
            assert!(!crashed.status.success(), "{name} did not stop the copy");
            if name == point {
                // Nothing is published before the failpoint.
                assert_eq!(snapshot(root, &["main", "copy"])?, before, "{name}");
                assert!(!locks(root)?.is_empty(), "abort keeps its locks");
                let refused = rgit(root, &["branch", "-c", "main", "copy"])?;
                assert_eq!(refused.status.code(), Some(128), "held locks refuse");
                clear_locks(root)?;
                rgit_ok(root, &["branch", "-c", "main", "copy"])?;
            } else {
                // The reference and reflog are published; the settings copy
                // is not, exactly as an interrupted C Git copy can leave.
                assert_eq!(
                    git_text(root, &["rev-parse", "copy"])?,
                    git_text(root, &["rev-parse", "main"])?
                );
                assert!(reflog(root, "copy")?.contains("Branch: copied"));
                assert!(!branch_config(root)?.contains("branch.copy."));
                clear_locks(root)?;
            }
            git(root, &["fsck", "--strict"])?;
            assert_eq!(
                git_text(root, &["rev-parse", "copy"])?,
                git_text(root, &["rev-parse", "main"])?,
                "{hash}/{backend}/{name}"
            );
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- worktree

fn worktree_list(root: &Path) -> Result<String> {
    // Compare worktree leaves; the two fixtures live under different roots.
    let text = git_text(root, &["worktree", "list", "--porcelain"])?;
    Ok(text
        .lines()
        .map(|line| match line.strip_prefix("worktree ") {
            Some(path) => format!(
                "worktree {}",
                path.rsplit(['/', '\\']).next().unwrap_or(path)
            ),
            None => line.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

#[test]
fn worktree_add_orphan_and_lock_match_c_git() -> Result {
    for (hash, backend) in MATRIX {
        let ours_base = tempfile::tempdir()?;
        let theirs_base = tempfile::tempdir()?;
        let ours = ours_base.path().join("repo");
        let theirs = theirs_base.path().join("repo");
        fs::create_dir(&ours)?;
        fs::create_dir(&theirs)?;
        if !history(&ours, hash, backend)? || !history(&theirs, hash, backend)? {
            continue;
        }
        let adds: &[&[&str]] = &[
            &["worktree", "add", "--orphan", "-b", "orph", "../wt-orph"],
            &["worktree", "add", "--orphan", "../wt-leaf"],
            &[
                "worktree", "add", "--lock", "--reason", "on usb", "../wt-lk", "HEAD",
            ],
            &["worktree", "add", "--lock", "../wt-lk2", "HEAD"],
            &[
                "worktree",
                "add",
                "--lock",
                "-b",
                "locked-branch",
                "../wt-lk3",
            ],
        ];
        for args in adds {
            git(&theirs, args)?;
            rgit_ok(&ours, args)?;
        }
        assert_eq!(
            worktree_list(&ours)?,
            worktree_list(&theirs)?,
            "{hash}/{backend}"
        );
        for leaf in ["wt-orph", "wt-leaf"] {
            let status = ["status", "--porcelain=v2", "--branch"];
            assert_eq!(
                git_text(&ours_base.path().join(leaf), &status)?,
                git_text(&theirs_base.path().join(leaf), &status)?,
            );
            assert_eq!(
                git_text(&ours_base.path().join(leaf), &["ls-files", "--stage"])?,
                ""
            );
        }
        for name in ["wt-lk", "wt-lk2", "wt-lk3"] {
            let locked =
                |root: &Path| fs::read(root.join(".git/worktrees").join(name).join("locked"));
            assert_eq!(locked(&ours)?, locked(&theirs)?, "{name}");
        }
        assert_eq!(refs(&ours)?, refs(&theirs)?);
        for args in [
            &["worktree", "add", "--orphan", "-b", "main", "../wt-bad"][..],
            &["worktree", "add", "--orphan", "-b", "topic", "../wt-bad2"],
            &[
                "worktree",
                "add",
                "--orphan",
                "-b",
                "x",
                "../wt-bad3",
                "HEAD",
            ],
        ] {
            same_status(&ours, args)?;
        }
        // Locked worktrees survive prune even when their checkout is gone.
        fs::remove_dir_all(ours_base.path().join("wt-lk2"))?;
        fs::remove_dir_all(theirs_base.path().join("wt-lk2"))?;
        same_stderr(&ours, &["worktree", "prune", "-n", "-v", "--expire=now"])?;
        git(&ours, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn worktree_prune_expire_matches_c_git() -> Result {
    for (hash, backend) in MATRIX {
        let ours_base = tempfile::tempdir()?;
        let theirs_base = tempfile::tempdir()?;
        let ours = ours_base.path().join("repo");
        let theirs = theirs_base.path().join("repo");
        fs::create_dir(&ours)?;
        fs::create_dir(&theirs)?;
        if !history(&ours, hash, backend)? || !history(&theirs, hash, backend)? {
            continue;
        }
        for root in [&ours, &theirs] {
            for leaf in ["../gone", "../live", "../held"] {
                git(root, &["worktree", "add", "-q", "--detach", leaf])?;
            }
            git(root, &["worktree", "lock", "../held"])?;
            let parent = root.parent().ok_or("parent")?;
            fs::remove_dir_all(parent.join("gone"))?;
            fs::remove_dir_all(parent.join("held"))?;
        }
        // Recent stale registrations survive an older expiry.
        same_stderr(
            &ours,
            &["worktree", "prune", "-n", "-v", "--expire=1.week.ago"],
        )?;
        same_stderr(&ours, &["worktree", "prune", "-n", "-v", "--expire=never"])?;
        same_stderr(&ours, &["worktree", "prune", "-n", "-v", "--expire=now"])?;
        rgit_ok(&ours, &["worktree", "prune", "--expire=1.week.ago"])?;
        assert!(ours.join(".git/worktrees/gone").exists());
        let pruned = rgit_ok(&ours, &["worktree", "prune", "-v", "--expire=now"])?;
        let expected = git(&theirs, &["worktree", "prune", "-v", "--expire=now"])?;
        assert_eq!(pruned.stderr, expected.stderr);
        assert_eq!(worktree_list(&ours)?, worktree_list(&theirs)?);
        assert!(!ours.join(".git/worktrees/gone").exists());
        assert!(ours.join(".git/worktrees/live").exists());
        assert!(ours.join(".git/worktrees/held").exists());
        git(&ours, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn worktree_prune_expire_failpoints_keep_registrations_recoverable() -> Result {
    for (hash, backend) in MATRIX {
        let base = tempfile::tempdir()?;
        let root = base.path().join("repo");
        fs::create_dir(&root)?;
        if !history(&root, hash, backend)? {
            continue;
        }
        git(&root, &["worktree", "add", "-q", "--detach", "../gone"])?;
        fs::remove_dir_all(base.path().join("gone"))?;
        let crashed = rgit_command(&root)
            .env("RGIT_FAILPOINT", "worktree.before-prune")
            .args(["worktree", "prune", "--expire=now"])
            .output()?;
        assert!(!crashed.status.success());
        assert!(
            root.join(".git/worktrees/gone").exists(),
            "{hash}/{backend}"
        );
        clear_locks(&root)?;
        rgit_ok(&root, &["worktree", "prune", "--expire=now"])?;
        assert!(!root.join(".git/worktrees/gone").exists());
        assert!(!git_text(&root, &["worktree", "list"])?.contains("gone"));
        git(&root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_branch_copy_and_worktree_prune_live_and_final_unmap() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for (hash, backend) in MATRIX {
        for phase in ["live", "final-unmap"] {
            let base = tempfile::tempdir()?;
            let root = base.path().join("repo");
            fs::create_dir(&root)?;
            if !history(&root, hash, backend)? {
                continue;
            }
            git(&root, &["worktree", "add", "-q", "--detach", "../gone"])?;
            fs::remove_dir_all(base.path().join("gone"))?;
            let binary = env!("CARGO_BIN_EXE_rgit");
            let root_text = root.to_str().ok_or("root path")?;
            let mut command = Command::new("python3");
            command.arg(&helper).arg(&root).arg(phase);
            for args in [
                &["branch", "-c", "main", "copy"][..],
                &["worktree", "prune", "--expire=now"],
            ] {
                command
                    .arg("::command::")
                    .arg(binary)
                    .arg("-C")
                    .arg(root_text);
                command.args(args);
            }
            isolate(&mut command);
            let result = command.output()?;
            assert!(result.status.success(), "{result:?}");
            let output = std::str::from_utf8(&result.stdout)?;
            if output.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                eprintln!("{output}");
                continue;
            }
            assert!(output.contains("STATUS PASS APFS"), "{output}");
            assert_eq!(
                output.matches("RESULT 0 ").count(),
                2,
                "{hash}/{backend}/{phase}: {output}"
            );
            assert_eq!(
                git_text(&root, &["rev-parse", "copy"])?,
                git_text(&root, &["rev-parse", "main"])?
            );
            assert!(reflog(&root, "copy")?.contains("Branch: copied"));
            assert!(branch_config(&root)?.contains("branch.copy.description main desc"));
            assert!(!root.join(".git/worktrees/gone").exists());
            // The mapped edit stays visible to an independent reader.
            assert_eq!(git_text(&root, &["diff", "--name-only"])?, "mapped\n");
            git(&root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[test]
fn native_apfs_branch_copy_and_worktree_prune_live_and_final_unmap() {
    eprintln!("SKIP native APFS branch copy and worktree prune gates require macOS");
}

// ---------------------------------------------------------------- diff

const WHITESPACE_BODY: &[u8] = b"x\n \tspace-tab\n\ttab-indent\n        eight-spaces\n            twelve \ncr\r\ntrail \r\n<<<<<<< ours\n=======\n>>>>>>> theirs\n \t trail \n    four\n\t    tab-four\n\n\n";

#[test]
fn diff_check_honors_core_whitespace_and_attributes() -> Result {
    for (hash, backend) in MATRIX {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        if !init(root, hash, backend)? {
            continue;
        }
        fs::write(root.join("f"), b"x\n")?;
        fs::write(root.join("g"), b"x\n")?;
        git(root, &["add", "f", "g"])?;
        git(root, &["commit", "-qm", "base"])?;
        fs::write(root.join("f"), WHITESPACE_BODY)?;
        fs::write(root.join("g"), WHITESPACE_BODY)?;
        same(root, &["diff", "--check"])?;
        for rules in [
            "",
            "-blank-at-eol",
            "tab-in-indent",
            "indent-with-non-tab",
            "indent-with-non-tab,tabwidth=4",
            "cr-at-eol",
            "-space-before-tab",
            "-blank-at-eof",
            "-trailing-space",
            "tab-in-indent,-space-before-tab",
            "trailing-space,-blank-at-eof",
            "bogus",
        ] {
            let pair = format!("core.whitespace={rules}");
            same(root, &["-c", &pair, "diff", "--check"])?;
        }
        same_status(
            root,
            &[
                "-c",
                "core.whitespace=tab-in-indent,indent-with-non-tab",
                "diff",
                "--check",
            ],
        )?;
        for attributes in [
            "f whitespace\n",
            "f -whitespace\n",
            "f whitespace=tab-in-indent,-blank-at-eof\n",
            "f whitespace=cr-at-eol\ng whitespace=indent-with-non-tab\n",
            "* !whitespace\n",
        ] {
            fs::write(root.join(".gitattributes"), attributes)?;
            same(root, &["diff", "--check"])?;
            same(
                root,
                &["-c", "core.whitespace=tab-in-indent", "diff", "--check"],
            )?;
        }
        fs::remove_file(root.join(".gitattributes"))?;
        git(root, &["add", "f", "g"])?;
        same(root, &["diff", "--cached", "--check"])?;
        same(root, &["diff", "--check", "HEAD"])?;
        git(root, &["commit", "-qm", "dirty"])?;
        same(root, &["diff", "--check", "HEAD~1", "HEAD"])?;
        same(root, &["diff", "--check"])?;
    }
    Ok(())
}

/// Reduce colored patch output to (leading SGR, text) per line.
fn styled(bytes: &[u8]) -> Vec<(Option<String>, String)> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(|line| {
            let style = line
                .strip_prefix("\x1b[")
                .and_then(|rest| rest.split_once('m'))
                .map(|(code, _)| code.to_string())
                .filter(|code| !code.is_empty());
            let mut text = String::new();
            let mut rest = line;
            while let Some(start) = rest.find('\x1b') {
                text.push_str(&rest[..start]);
                rest = rest[start..].split_once('m').map_or("", |(_, tail)| tail);
            }
            text.push_str(rest);
            (style, text)
        })
        .collect()
}

#[test]
fn diff_color_moved_modes_match_c_git() -> Result {
    for (hash, backend) in MATRIX {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        if !init(root, hash, backend)? {
            continue;
        }
        fs::write(
            root.join("f"),
            "head\nalpha line number one here\nalpha line number two here\nbeta line number one here\nbeta line number two here\nk1\nk2\nk3\nk4\nk5\nk6\nk7\ntail\n",
        )?;
        fs::write(
            root.join("a.rs"),
            "fn alpha() {\n    let first = compute_value(1);\n    let second = compute_value(2);\n    let third = compute_value(3);\n}\nmiddle\nx\ny\nz\nw\nv\nfn beta() {\n}\n",
        )?;
        fs::write(root.join("g"), "head\nab\nk1\nk2\nk3\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;
        fs::write(
            root.join("f"),
            "head\nk1\nk2\nk3\nbeta line number one here\nbeta line number two here\nk4\nk5\nk6\nk7\nalpha line number one here\nalpha line number two here\ntail\n",
        )?;
        fs::write(
            root.join("a.rs"),
            "fn alpha() {\n}\nmiddle\nx\ny\nz\nw\nv\nfn beta() {\n    let first = compute_value(1);\n    let second = compute_value(2);\n    let third = compute_value(3);\n}\n",
        )?;
        fs::write(root.join("g"), "head\nk1\nk2\nk3\nab\n")?;
        for mode in [
            "--color-moved",
            "--color-moved=no",
            "--color-moved=default",
            "--color-moved=plain",
            "--color-moved=blocks",
            "--color-moved=zebra",
            "--color-moved=dimmed-zebra",
        ] {
            let args = ["diff", "--color=always", mode];
            let expected = git(root, &args)?;
            let actual = rgit_ok(root, &args)?;
            assert_eq!(
                styled(&actual.stdout),
                styled(&expected.stdout),
                "{hash}/{backend} {mode}"
            );
        }
        // Without color, moved detection changes nothing.
        same(root, &["diff", "--color-moved=zebra"])?;
        let configured = ["-c", "diff.colorMoved=plain", "diff", "--color=always"];
        assert_eq!(
            styled(&rgit_ok(root, &configured)?.stdout),
            styled(&git(root, &configured)?.stdout)
        );
        same_status(root, &["diff", "--color-moved=sideways"])?;
    }
    Ok(())
}
