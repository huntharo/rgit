//! PWR-712. Independent histories and byte comparisons against the installed Git.
use crate::support::{Result, git, git_command};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
use tempfile::{TempDir, tempdir};

fn init(hash: &str) -> Result<TempDir> {
    let dir = tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    Ok(dir)
}
fn commit(root: &Path, msg: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-m", msg])?;
    Ok(())
}
fn run(root: &Path, args: &[&str], rust: bool) -> Result<Output> {
    let mut cmd = if rust {
        let mut c = Command::new(env!("CARGO_BIN_EXE_rgit"));
        c.current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
            .env("GIT_CONFIG_COUNT", "0")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
        c
    } else {
        git_command(root)
    };
    cmd.env("LC_ALL", "C")
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        .args(args);
    if rust {
        crate::support::in_process(&cmd, &[])
    } else {
        Ok(cmd.output()?)
    }
}
fn compare(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let expected = run(root, args, false)?;
    let actual = run(root, args, true)?;
    assert!(expected.status.success(), "git {args:?} {expected:?}");
    assert!(
        actual.status.success()
            && actual.stdout == expected.stdout
            && actual.stderr == expected.stderr,
        "{args:?}\ngit {expected:?}\nrgit {actual:?}"
    );
    Ok(actual.stdout)
}
fn check(root: &Path, args: &[&str]) -> Result {
    assert!(!compare(root, args)?.is_empty(), "{args:?}");
    Ok(())
}
fn rev(root: &Path, name: &str) -> Result<String> {
    Ok(String::from_utf8(git(root, &["rev-parse", name])?.stdout)?
        .trim()
        .to_owned())
}

// upstream=t4003
// upstream=t4005
// upstream=t4009
#[test]
fn index_copy_sources_and_destinations() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        fs::write(root.join("map"), "north\nsouth\neast\nwest\n")?;
        fs::write(root.join("log"), "sun\nmoon\n")?;
        commit(root, "survey")?;
        fs::copy(root.join("map"), root.join("chart"))?;
        fs::copy(root.join("log"), root.join("journal"))?;
        git(root, &["mv", "log", "record"])?;
        git(root, &["add", "-A"])?;
        for mode in ["-p", "--raw", "-z", "--name-status"] {
            check(
                root,
                &["diff-index", "--find-copies-harder", "-C", mode, "HEAD"],
            )?;
        }
        check(
            root,
            &[
                "diff-index",
                "--cached",
                "-C",
                "-C",
                "--name-status",
                "HEAD",
            ],
        )?;
        fs::write(root.join("chart"), "north\nsouth\neast\nup\n")?;
        git(root, &["add", "chart"])?;
        check(
            root,
            &[
                "diff-index",
                "-C",
                "--find-copies-harder",
                "--name-status",
                "HEAD",
            ],
        )?;
    }
    Ok(())
}

// upstream=t4016
// upstream=t4023
// upstream=t4037
#[test]
fn quoted_paths_type_changes_and_directory_rows() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    fs::create_dir(root.join("oak"))?;
    fs::write(root.join("oak/old é"), "seed\n")?;
    fs::write(root.join("oak/bud"), "spring\n")?;
    commit(root, "plant")?;
    git(root, &["mv", "oak/old é", "oak/new é"])?;
    for mode in ["--numstat", "--stat", "--summary"] {
        check(root, &["diff", mode, "-M", "HEAD"])?;
    }
    // Construct a symbolic link in the index without requiring native symlink privileges.
    let id = rev(root, "HEAD:oak/bud")?;
    git(
        root,
        &[
            "update-index",
            "--cacheinfo",
            &format!("120000,{id},oak/bud"),
        ],
    )?;
    git(root, &["commit", "-m", "graft"])?;
    for opts in [&["-B", "-M"][..], &["-t"], &["-t", "-z"]] {
        let mut args = vec!["diff-tree", "-r", "--name-status"];
        args.extend(opts);
        args.extend(["HEAD^", "HEAD"]);
        check(root, &args)?;
    }
    Ok(())
}

// upstream=t4024
// upstream=t4029
#[test]
fn common_edges_and_empty_context() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    let lines = |word: &str| {
        format!(
            "{}\n \n{word}\n\n{}",
            "before\n".repeat(80),
            "after\n".repeat(80)
        )
    };
    fs::write(root.join("notes"), lines("one"))?;
    commit(root, "first")?;
    fs::write(root.join("notes"), lines("two"))?;
    check(root, &["diff", "-U0"])?;
    for value in ["true", "false"] {
        git(root, &["config", "diff.suppressBlankEmpty", value])?;
        check(root, &["diff"])?;
    }
    Ok(())
}

// upstream=t4031
// upstream=t4043
#[test]
fn binary_rewrite_rename_and_driver_refusal() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    fs::write(root.join("block"), b"\0amber\n".repeat(160))?;
    fs::write(root.join("seed"), b"s\0eed")?;
    commit(root, "binary")?;
    fs::write(root.join("block"), b"\0violet\n".repeat(160))?;
    for mode in ["--numstat", "--stat", "--summary"] {
        check(root, &["diff", "-B", mode])?;
    }
    // Deflate streams need not be byte-identical. Check the complete header
    // and have Git validate each patch and its reverse against the index.
    let args = ["diff", "-B", "--binary"];
    let expected = git(root, &args)?.stdout;
    let actual = run(root, &args, true)?;
    assert!(
        actual.status.success() && actual.stderr.is_empty(),
        "{actual:?}"
    );
    let header = |bytes: &[u8]| {
        bytes
            .split_inclusive(|&b| b == b'\n')
            .take(4)
            .flatten()
            .copied()
            .collect::<Vec<_>>()
    };
    assert_eq!(header(&expected), header(&actual.stdout));
    let old = rev(root, ":block")?;
    let new = String::from_utf8(git(root, &["hash-object", "block"])?.stdout)?;
    for patch in [expected, actual.stdout] {
        fs::write(root.join(".git/block.patch"), patch)?;
        git(root, &["apply", "--cached", ".git/block.patch"])?;
        assert_eq!(rev(root, ":block")?, new.trim());
        git(root, &["apply", "--cached", "-R", ".git/block.patch"])?;
        assert_eq!(rev(root, ":block")?, old);
    }
    fs::write(root.join(".gitattributes"), "block diff=printer\n")?;
    git(
        root,
        &["config", "diff.printer.textconv", "unavailable-printer"],
    )?;
    let refused = run(root, &["diff", "-B"], true)?;
    assert!(
        !refused.status.success() && String::from_utf8_lossy(&refused.stderr).contains("textconv"),
        "{refused:?}"
    );
    check(root, &["diff", "--no-textconv", "-B"])?;
    git(root, &["mv", "seed", "sprout"])?;
    git(root, &["commit", "-m", "rename"])?;
    check(root, &["show", "--format=", "--numstat", "-C", "HEAD"])?;
    check(
        root,
        &[
            "show",
            "--format=",
            "--raw",
            "--binary",
            "--numstat",
            "-C",
            "HEAD",
        ],
    )?;
    check(root, &["diff", "--binary", "-C", "HEAD^", "HEAD"])?;
    Ok(())
}

// upstream=t4062
// upstream=t4064
#[test]
fn pickaxe_and_object_endpoints() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = init(hash)?;
        let root = dir.path();
        fs::create_dir(root.join("bin"))?;
        fs::write(root.join("bin/one"), "0 red\n")?;
        commit(root, "red")?;
        let blob = rev(root, "HEAD:bin/one")?;
        let tree = rev(root, "HEAD:bin")?;
        fs::write(root.join("bin/one"), "1 blue\n")?;
        fs::write(root.join("other"), "untouched by search\n")?;
        commit(root, "blue")?;
        for pattern in [&["-S0"][..], &["-G^0"], &["-S[0]", "--pickaxe-regex"]] {
            let mut args = vec!["diff", "--name-only"];
            args.extend(pattern);
            args.extend(["HEAD^", "HEAD"]);
            assert_eq!(compare(root, &args)?, b"bin/one\n");
        }
        for oid in [blob, tree] {
            let opt = format!("--find-object={oid}");
            check(root, &["log", "--format=%s", "--name-status", "-t", &opt])?;
            check(root, &["diff-tree", "--name-status", &opt, "HEAD"])?;
            check(root, &["diff", "--name-only", &opt, "HEAD^", "HEAD"])?;
        }
        check(
            root,
            &[
                "diff",
                "--name-only",
                "--find-object",
                "HEAD^:bin/one",
                "HEAD^",
                "HEAD",
            ],
        )?;
        let linked = rev(root, "HEAD^")?;
        git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{linked},vendor"),
            ],
        )?;
        git(root, &["commit", "-m", "reference"])?;
        check(root, &["log", "--format=%s", "--find-object", &linked])?;
    }
    Ok(())
}

// upstream=t4066
// upstream=t4217
#[test]
fn date_filter_and_delayed_merge_output() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    for (day, word) in [("05", "first"), ("01", "skew"), ("06", "tip")] {
        fs::write(root.join("story"), format!("{word}\n"))?;
        git(root, &["add", "story"])?;
        let output = git_command(root)
            .env("GIT_COMMITTER_DATE", format!("2026-01-{day}T00:00:00Z"))
            .args(["commit", "-m", word])
            .output()?;
        assert!(output.status.success(), "{output:?}");
    }
    let since = "--since-as-filter=2026-01-03T00:00:00Z";
    assert_eq!(
        compare(root, &["log", "--format=%s", "--children", since])?,
        b"tip\nfirst\n"
    );
    check(root, &["log", "--oneline", "--children"])?;
    git(root, &["checkout", "-b", "side", "HEAD^"])?;
    fs::write(root.join("story"), "side\n")?;
    commit(root, "side")?;
    git(root, &["checkout", "main"])?;
    let conflict = git_command(root)
        .args(["merge", "--no-commit", "side"])
        .output()?;
    assert_eq!(conflict.status.code(), Some(1));
    fs::write(root.join("story"), "together\n")?;
    commit(root, "combine")?;
    for rev in ["HEAD:story", "HEAD^:story", "HEAD~2:story"] {
        check(
            root,
            &[
                "diff-tree",
                "-c",
                "--format=%s",
                "--name-status",
                "--find-object",
                rev,
                "HEAD",
            ],
        )?;
    }
    check(
        root,
        &[
            "log",
            "-1",
            "--cc",
            "--stat",
            "-p",
            "--color-moved",
            "--format=%s",
        ],
    )?;
    check(
        root,
        &[
            "log",
            "-1",
            "--stat",
            "-p",
            "--color-moved",
            "--format=%s",
            "HEAD^",
        ],
    )?;
    fs::write(root.join("story"), "moving text\nstable\nanother\n")?;
    commit(root, "verse")?;
    fs::write(root.join("story"), "stable\nanother\nmoving text\n")?;
    commit(root, "reorder")?;
    check(
        root,
        &[
            "log",
            "-1",
            "-p",
            "--color=always",
            "--color-moved=plain",
            "--format=%s",
        ],
    )?;
    Ok(())
}

// upstream=t8009
// upstream=t7813
#[test]
fn topic_parent_blame_and_byte_grep() -> Result {
    let dir = init("sha1")?;
    let root = dir.path();
    fs::write(root.join("page"), "shared\nbase\n")?;
    commit(root, "base")?;
    git(root, &["checkout", "-b", "topic"])?;
    fs::write(root.join("page"), "shared\nfeature\n")?;
    commit(root, "side")?;
    git(root, &["checkout", "main"])?;
    fs::write(root.join("latin"), b"Cr\xe8me BLEUE\nplain\n")?;
    commit(root, "trunk")?;
    git(root, &["merge", "--no-ff", "-m", "join", "topic"])?;
    check(
        root,
        &[
            "blame",
            "--porcelain",
            "--first-parent",
            "HEAD",
            "--",
            "page",
        ],
    )?;
    check(
        root,
        &[
            "blame",
            "--porcelain",
            "--first-parent",
            "--reverse",
            "HEAD~2..HEAD",
            "--",
            "page",
        ],
    )?;
    let args = ["grep", "-i", "bleue", "--", "latin"];
    assert_eq!(compare(root, &args)?, b"latin:Cr\xe8me BLEUE\n");
    let perl = ["grep", "--perl-regexp", "-i", "bleue", "--", "latin"];
    let probe = run(root, &perl, false)?;
    if probe.status.success() {
        check(root, &perl)?;
    } else {
        assert!(
            String::from_utf8_lossy(&probe.stderr).contains("Perl-compatible"),
            "{probe:?}"
        );
        eprintln!("Git lacks PCRE support, using literal oracle");
        assert_eq!(run(root, &perl, true)?.stdout, git(root, &args)?.stdout);
    }
    let look = run(
        root,
        &["grep", "-P", "-o", "BL(?=EUE)", "--", "latin"],
        true,
    )?;
    assert!(look.status.success());
    assert_eq!(look.stdout, b"latin:BL\n");
    let refused = run(root, &["grep", "-P", "(?R)"], true)?;
    assert!(
        !refused.status.success()
            && String::from_utf8_lossy(&refused.stderr).contains("unsupported capability")
    );
    Ok(())
}

// Compare exported payloads independently of tar padding and PAX metadata.
fn letter(archive: &[u8]) -> Result<&[u8]> {
    let mut bytes = archive;
    while bytes.len() >= 512 && bytes[0] != 0 {
        let (header, body) = bytes.split_at(512);
        let size = usize::from_str_radix(
            std::str::from_utf8(&header[124..136])?.trim_matches(['\0', ' ']),
            8,
        )?;
        if header.starts_with(b"letter\0") {
            return Ok(&body[..size]);
        }
        bytes = &body[size.next_multiple_of(512)..];
    }
    Err("missing archived letter".into())
}

// upstream=t0022
// upstream=t0023
// upstream=t0024
#[test]
fn crlf_rename_mail_and_archive() -> Result {
    let mut expected = None;
    for rust in [false, true] {
        let dir = init("sha1")?;
        let root = dir.path();
        git(root, &["config", "core.autocrlf", "true"])?;
        git(root, &["config", "user.name", "Test"])?;
        git(root, &["config", "user.email", "test@example.invalid"])?;
        fs::write(root.join("draft"), b"a\r\nb\r\n")?;
        commit(root, "base")?;
        git(root, &["mv", "draft", "letter"])?;
        commit(root, "rename")?;
        check(root, &["diff-tree", "-M", "-r", "--name-status", "HEAD"])?;
        fs::write(root.join("letter"), b"a\r\nblue\r\n")?;
        commit(root, "paint")?;
        let mail = git(root, &["format-patch", "-1", "--stdout"])?.stdout;
        fs::write(root.join(".git/paint.mbox"), mail)?;
        git(root, &["reset", "--hard", "HEAD^"])?;
        let am = run(root, &["am", "-3", ".git/paint.mbox"], rust)?;
        assert!(am.status.success(), "{am:?}");
        let bytes = fs::read(root.join("letter"))?;
        assert_eq!(bytes, b"a\r\nblue\r\n");
        let state = (rev(root, "HEAD^{tree}")?, bytes, am.stdout);
        if let Some(reference) = &expected {
            assert_eq!(reference, &state);
        } else {
            expected = Some(state);
        }
        let args = ["diff-files", "--exit-code", "--name-status"];
        // Each implementation inspects its own freshly applied mailbox first.
        let diff = run(root, &args, rust)?;
        assert!(
            diff.status.success() && diff.stdout.is_empty() && diff.stderr.is_empty(),
            "{diff:?}"
        );
        assert_eq!(git(root, &["show", ":letter"])?.stdout, b"a\nblue\n");
        // The journal publishes a precomputed index. C Git's stat-only
        // diff-files needs a stat refresh when crossing implementations.
        if rust {
            git(root, &["update-index", "--refresh"])?;
        }
        assert!(compare(root, &args)?.is_empty());
        for (setting, content) in [
            ("true", b"a\r\nblue\r\n".as_slice()),
            ("input", b"a\nblue\n"),
        ] {
            git(root, &["config", "core.autocrlf", setting])?;
            let args = ["archive", "--format=tar", "HEAD"];
            let expected = git(root, &args)?;
            let actual = run(root, &args, true)?;
            assert!(actual.status.success() && actual.stderr.is_empty());
            assert_eq!(letter(&expected.stdout)?, content);
            assert_eq!(letter(&actual.stdout)?, letter(&expected.stdout)?);
        }
    }
    Ok(())
}
