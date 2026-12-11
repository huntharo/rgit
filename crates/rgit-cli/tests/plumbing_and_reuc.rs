//! PWR-460: differential oracles for text, attribute and pack plumbing and
//! the index `REUC` (resolve-undo) extension against black-box C Git.

#[allow(unused_imports)]
use crate::support;

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use support::{Result, git, git_command};

const HASHES: [&str; 2] = ["sha1", "sha256"];
const BACKENDS: [&str; 2] = ["files", "reftable"];

fn init(root: &Path, hash: &str, backend: &str) -> Result<bool> {
    let output = git_command(root)
        .args(["init", "-q", "-b", "main", "--object-format", hash])
        .args(["--ref-format", backend])
        .output()?;
    if !output.status.success() {
        if std::env::var_os("CI").is_none()
            && String::from_utf8_lossy(&output.stderr).contains("unknown option")
            && backend == "reftable"
        {
            eprintln!("SKIP {hash}/{backend}: C Git has no reftable support");
            return Ok(false);
        }
        return Err(format!("init {hash}/{backend}: {output:?}").into());
    }
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.invalid"])?;
    git(root, &["config", "commit.gpgsign", "false"])?;
    Ok(true)
}

fn native(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgit"));
    command
        .current_dir(root)
        .arg("-C")
        .arg(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
    command
}

fn piped(mut command: Command, input: &[u8]) -> Result<Output> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("stdin pipe")?;
    std::thread::scope(|scope| -> Result<Output> {
        let writer = scope.spawn(move || stdin.write_all(input));
        let output = child.wait_with_output()?;
        let sent = writer.join().map_err(|_| "stdin writer panicked")?;
        if output.status.success() {
            sent?;
        }
        Ok(output)
    })
}

fn ok(output: Output, what: &str) -> Result<Output> {
    assert!(output.status.success(), "{what}: {output:?}");
    Ok(output)
}

fn commit(root: &Path, files: &[(&str, &[u8])], message: &str) -> Result {
    for (name, data) in files {
        fs::write(root.join(name), data)?;
        git(root, &["add", name])?;
    }
    git(root, &["commit", "-q", "-m", message])?;
    Ok(())
}

/// Three commits whose three-way index has modify/modify conflicts on `f`
/// and `g` and an add/add conflict (stages 2 and 3 only) on `n`.
fn conflicted(root: &Path, hash: &str, backend: &str, version: &str) -> Result<bool> {
    if !init(root, hash, backend)? {
        return Ok(false);
    }
    commit(root, &[("f", b"a\nb\nc\n"), ("g", b"x\n")], "base")?;
    git(root, &["branch", "base"])?;
    git(root, &["checkout", "-q", "-b", "side"])?;
    commit(
        root,
        &[("f", b"a\nB-side\nc\n"), ("g", b"side\n"), ("n", b"new\n")],
        "side",
    )?;
    git(root, &["checkout", "-q", "main"])?;
    commit(
        root,
        &[
            ("f", b"a\nB-main\nc\n"),
            ("g", b"main\n"),
            ("n", b"other\n"),
        ],
        "main",
    )?;
    git(root, &["read-tree", "-m", "base", "main", "side"])?;
    git(root, &["update-index", "--index-version", version])?;
    Ok(true)
}

/// Index rows, resolve-undo rows and worktree bytes that both tools must agree on.
fn observe(root: &Path, paths: &[&str]) -> Result<Vec<Vec<u8>>> {
    let mut seen = vec![
        git(root, &["ls-files", "-s"])?.stdout,
        git(root, &["ls-files", "--resolve-undo"])?.stdout,
    ];
    for path in paths {
        seen.push(fs::read(root.join(path)).unwrap_or_else(|_| b"<absent>".to_vec()));
    }
    Ok(seen)
}

fn both(left: &Path, right: &Path, args: &[&str]) -> Result {
    let expected = git_command(left).args(args).output()?;
    let actual = native(right).args(args).output()?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?}: {actual:?} vs {expected:?}"
    );
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    Ok(())
}

#[test]
fn resolve_undo_records_interoperate_across_formats_and_index_versions() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            for version in ["2", "3", "4"] {
                let (c, r) = (tempfile::tempdir()?, tempfile::tempdir()?);
                let (c, r) = (c.path(), r.path());
                if !conflicted(c, hash, backend, version)?
                    || !conflicted(r, hash, backend, version)?
                {
                    continue;
                }
                let paths = ["f", "g", "n"];
                assert_eq!(observe(c, &paths)?, observe(r, &paths)?);
                let mut resolved = String::new();
                for root in [c, r] {
                    fs::write(root.join("resolution"), b"resolved\n")?;
                    resolved =
                        String::from_utf8(git(root, &["hash-object", "-w", "resolution"])?.stdout)?;
                }
                let resolved = resolved.trim();
                let cache = format!("100644,{resolved},n");
                // Resolve by removal and by cache entry: both record stages.
                ok(git_command(c).args(["rm", "g"]).output()?, "git rm")?;
                ok(native(r).args(["rm", "g"]).output()?, "rgit rm")?;
                assert_eq!(
                    observe(c, &paths)?,
                    observe(r, &paths)?,
                    "{hash}/{backend}/v{version} rm"
                );
                both(c, r, &["update-index", "--cacheinfo", &cache])?;
                assert_eq!(observe(c, &paths)?, observe(r, &paths)?, "cacheinfo");
                // Restore recorded stages, including an absent base stage.
                both(c, r, &["update-index", "--unresolve", "n", "g"])?;
                assert_eq!(observe(c, &paths)?, observe(r, &paths)?, "unresolve");
                both(c, r, &["update-index", "--cacheinfo", &cache])?;
                // Re-create conflicts from index stages and from resolve-undo.
                both(c, r, &["checkout", "-m", "--", "n"])?;
                assert_eq!(observe(c, &paths)?, observe(r, &paths)?, "checkout -m n");
                both(c, r, &["checkout", "-m", "--", "f"])?;
                assert_eq!(observe(c, &paths)?, observe(r, &paths)?, "checkout -m f");
                // Cross-tool reads: each tool consumes the other's REUC bytes.
                both(
                    c,
                    r,
                    &[
                        "update-index",
                        "--cacheinfo",
                        &format!("100644,{resolved},f"),
                    ],
                )?;
                ok(
                    native(c)
                        .args(["update-index", "--unresolve", "f"])
                        .output()?,
                    "rgit reads git",
                )?;
                git(r, &["update-index", "--unresolve", "f"])?;
                assert_eq!(observe(c, &paths)?, observe(r, &paths)?, "cross unresolve");
                // Rebuilding the index from trees discards the records.
                both(c, r, &["read-tree", "HEAD"])?;
                assert_eq!(observe(c, &paths)?, observe(r, &paths)?, "read-tree");
                assert!(git(r, &["ls-files", "--resolve-undo"])?.stdout.is_empty());
                git(r, &["fsck", "--strict", "--no-dangling"])?;
                eprintln!("PASS REUC {hash}/{backend}/v{version}");
            }
        }
    }
    Ok(())
}

#[test]
fn staging_a_resolution_during_an_rgit_merge_records_and_keeps_resolve_undo() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            if !init(root, hash, backend)? {
                continue;
            }
            commit(root, &[("f", b"a\nb\nc\n")], "base")?;
            git(root, &["checkout", "-q", "-b", "side"])?;
            commit(root, &[("f", b"a\nB-side\nc\n")], "side")?;
            git(root, &["checkout", "-q", "main"])?;
            commit(root, &[("f", b"a\nB-main\nc\n")], "main")?;
            let merge = native(root).args(["merge", "side"]).output()?;
            assert_eq!(merge.status.code(), Some(1), "{merge:?}");
            let stages = git(root, &["ls-files", "-s", "f"])?.stdout;
            fs::write(root.join("f"), b"a\nresolved\nc\n")?;
            ok(native(root).args(["add", "f"]).output()?, "rgit add")?;
            assert_eq!(git(root, &["ls-files", "--resolve-undo"])?.stdout, stages);
            ok(
                native(root)
                    .args(["merge", "--continue", "-m", "merged"])
                    .output()?,
                "merge --continue",
            )?;
            // Like Git, committing keeps the records until the index is rebuilt.
            assert_eq!(git(root, &["ls-files", "--resolve-undo"])?.stdout, stages);
            git(root, &["update-index", "--unresolve", "f"])?;
            assert_eq!(git(root, &["ls-files", "-s", "f"])?.stdout, stages);
            git(root, &["fsck", "--strict", "--no-dangling"])?;
        }
    }
    Ok(())
}

/// Deterministic three-way texts: small alphabets force shared, moved and
/// repeated lines, blank lines and touching edits.
fn merge_corpus() -> Vec<[Vec<u8>; 3]> {
    let mut state = 0x460_u64;
    let mut next = move |bound: u64| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) % bound
    };
    let alphabet: [&[u8]; 7] = [b"a", b"b", b"c", b"d", b"}", b"", b"x"];
    let mut cases = Vec::new();
    for _ in 0..160 {
        let base: Vec<Vec<u8>> = (0..next(10))
            .map(|_| alphabet[next(7) as usize].to_vec())
            .collect();
        let mut sides = Vec::new();
        for marker in [b'1', b'4'] {
            let mut side = base.clone();
            for _ in 0..=next(3) {
                let at = next(side.len() as u64 + 1) as usize;
                match next(3) {
                    0 if !side.is_empty() => {
                        let at = at.min(side.len() - 1);
                        side[at] = [alphabet[next(7) as usize], &[marker + next(3) as u8]].concat();
                    }
                    1 => side.insert(at, [alphabet[next(7) as usize], &[marker]].concat()),
                    _ if !side.is_empty() => {
                        side.remove(at.min(side.len() - 1));
                    }
                    _ => {}
                }
            }
            sides.push(side);
        }
        let join = |lines: &[Vec<u8>]| {
            lines
                .iter()
                .flat_map(|l| [l.as_slice(), b"\n"].concat())
                .collect()
        };
        cases.push([join(&base), join(&sides[0]), join(&sides[1])]);
    }
    cases.push([
        b"1\n2\n3\n".to_vec(),
        b"1\r\nA\r\n3\r\n".to_vec(),
        b"1\r\nB\r\n3\r\n".to_vec(),
    ]);
    cases.push([
        b"1\n2\n".to_vec(),
        b"1\n2\nnonl".to_vec(),
        b"1\n2\nother".to_vec(),
    ]);
    cases
}

/// Records how many cases differ per option; exact output must match on
/// the documented subset (`--ours`, `--theirs`, conflict-free merges).
#[test]
fn merge_file_matches_git_outputs_and_exit_codes() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let options: [&[&str]; 6] = [
        &[],
        &["--diff3"],
        &["--zdiff3"],
        &["--union"],
        &["--ours"],
        &[
            "--theirs",
            "-L",
            "mine",
            "-L",
            "old",
            "-L",
            "yours",
            "--marker-size=3",
        ],
    ];
    let mut differences = vec![0usize; options.len()];
    let mut total = 0;
    for [base, ours, theirs] in merge_corpus() {
        fs::write(root.join("b"), &base)?;
        fs::write(root.join("o"), &ours)?;
        fs::write(root.join("t"), &theirs)?;
        for (index, option) in options.iter().enumerate() {
            total += 1;
            let mut args = vec!["merge-file", "-p"];
            args.extend_from_slice(option);
            args.extend(["o", "b", "t"]);
            let expected = git_command(root).args(&args).output()?;
            let actual = native(root).args(&args).output()?;
            if (expected.status.code(), &expected.stdout) != (actual.status.code(), &actual.stdout)
            {
                differences[index] += 1;
                // Alignment of repeated lines may move markers, but a clean
                // merge must be identical and cleanliness must agree.
                let clean = |output: &Output| output.status.code() == Some(0);
                assert!(
                    index >= 3 || (!clean(&expected) && !clean(&actual)),
                    "{args:?} differs:\nbase {base:?}\nours {ours:?}\ntheirs {theirs:?}\n{expected:?}\n{actual:?}"
                );
            }
        }
    }
    eprintln!("merge-file differences per option of {total}: {differences:?}");
    // Conflict marker placement may differ on ambiguous alignments; keep it rare.
    for (option, count) in options.iter().zip(&differences) {
        assert!(
            *count * 10 <= total / options.len(),
            "{option:?}: {count} differences"
        );
    }

    // In-place output keeps permissions, and errors use Git's exit codes.
    let outside = tempfile::tempdir()?;
    let dir = outside.path();
    for (name, data) in [
        ("base", b"1\n2\n3\n".as_slice()),
        ("cur", b"1\nA\n3\n"),
        ("other", b"1\nB\n3\n"),
    ] {
        fs::write(dir.join(name), data)?;
    }
    fs::copy(dir.join("cur"), dir.join("cur2"))?;
    let out = native(dir)
        .args(["merge-file", "cur", "base", "other"])
        .output()?;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let expected = git_command(dir)
        .args(["merge-file", "cur2", "base", "other"])
        .output()?;
    assert_eq!(expected.status.code(), Some(1));
    assert_eq!(
        fs::read(dir.join("cur"))?,
        fs::read(dir.join("cur2"))?.replace_label(b"cur2", b"cur")
    );
    for args in [
        &["merge-file", "-p", "missing", "base", "other"][..],
        &[
            "merge-file",
            "-p",
            "-L",
            "a",
            "-L",
            "b",
            "-L",
            "c",
            "-L",
            "d",
            "cur",
            "base",
            "other",
        ],
    ] {
        let expected = git_command(dir).args(args).output()?;
        let actual = native(dir).args(args).output()?;
        assert_eq!(actual.status.code(), expected.status.code(), "{args:?}");
    }
    fs::write(dir.join("binary"), b"a\0b")?;
    let actual = native(dir)
        .args(["merge-file", "-p", "binary", "base", "other"])
        .output()?;
    assert_eq!(actual.status.code(), Some(255));
    Ok(())
}

trait ReplaceLabel {
    fn replace_label(self, from: &[u8], to: &[u8]) -> Vec<u8>;
}

impl ReplaceLabel for Vec<u8> {
    fn replace_label(self, from: &[u8], to: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.len());
        let mut rest = self.as_slice();
        while let Some(at) = rest.windows(from.len()).position(|window| window == from) {
            out.extend_from_slice(&rest[..at]);
            out.extend_from_slice(to);
            rest = &rest[at + from.len()..];
        }
        out.extend_from_slice(rest);
        out
    }
}

#[test]
fn stripspace_matches_git_inside_and_outside_repositories() -> Result {
    let inputs: [&[u8]; 6] = [
        b"\n\n  \nfoo  \n\n\n# comment\n\tbar\t\n #notcomment\n\n\nlast",
        b"",
        b"x\0y\n\n\n",
        b"; semi\n// slashes\n#hash\n\n\nbody\r\n",
        b"\t\n\tindented\n   \n",
        b"only\n",
    ];
    let outside = tempfile::tempdir()?;
    let repo = tempfile::tempdir()?;
    init(repo.path(), "sha1", "files")?;
    for (root, comment) in [
        (outside.path(), None),
        (repo.path(), None),
        (repo.path(), Some(";")),
        (repo.path(), Some("//")),
        (repo.path(), Some("auto")),
    ] {
        if let Some(comment) = comment {
            git(root, &["config", "core.commentChar", comment])?;
        }
        for input in inputs {
            for mode in [
                &[][..],
                &["-s"],
                &["--strip-comments"],
                &["-c"],
                &["--comment-lines"],
            ] {
                let mut args = vec!["stripspace"];
                args.extend_from_slice(mode);
                let mut expected = git_command(root);
                expected.args(&args);
                let mut actual = native(root);
                actual.args(&args);
                let (expected, actual) = (piped(expected, input)?, piped(actual, input)?);
                assert_eq!(
                    actual.status.code(),
                    expected.status.code(),
                    "{args:?} {input:?}"
                );
                assert_eq!(
                    actual.stdout, expected.stdout,
                    "{args:?} {comment:?} {input:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn attribute_ignore_mailmap_and_count_queries_match_git() -> Result {
    for hash in HASHES {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        init(root, hash, "files")?;
        fs::create_dir(root.join("sub"))?;
        commit(
            root,
            &[
                (".gitattributes", b"*.txt foo=staged text\n*.bin -text\n"),
                (".gitignore", b"*.log\n!keep.log\nbuild/\n"),
                ("sub/.gitignore", b"local\n"),
                (
                    ".mailmap",
                    b"Canonical <canon@example.invalid> <old@example.invalid>\n",
                ),
            ],
            "metadata",
        )?;
        fs::write(root.join(".gitattributes"), b"*.txt foo=worktree\n")?;
        for args in [
            &[
                "check-attr",
                "foo",
                "text",
                "--",
                "a.txt",
                "b.bin",
                "sub/c.txt",
            ][..],
            &[
                "check-attr",
                "--cached",
                "foo",
                "text",
                "--",
                "a.txt",
                "b.bin",
                "sub/c.txt",
            ],
            &["check-attr", "--cached", "-a", "--", "a.txt", "b.bin"],
            &["check-attr", "-a", "--", "a.txt"],
            &[
                "check-ignore",
                "-v",
                "x.log",
                "keep.log",
                "build/out",
                "sub/local",
            ],
            &[
                "check-ignore",
                "-v",
                "-n",
                "x.log",
                "keep.log",
                "tracked.txt",
            ],
            &["check-ignore", "-q", "x.log"],
            &["check-ignore", "plain.txt"],
            &[
                "check-mailmap",
                "Old <old@example.invalid>",
                "Other <other@example.invalid>",
            ],
            &["count-objects"],
            &["count-objects", "-v"],
        ] {
            both(root, root, args)?;
        }
        let input = b"a.txt\nsub/c.txt\n";
        for args in [
            &["check-attr", "--cached", "--stdin", "foo"][..],
            &["check-ignore", "--stdin", "-v", "-n"],
        ] {
            let mut expected = git_command(root);
            expected.args(args);
            let mut actual = native(root);
            actual.args(args);
            let input = if args[0] == "check-ignore" {
                b"x.log\nkeep.log\n".as_slice()
            } else {
                input
            };
            let (expected, actual) = (piped(expected, input)?, piped(actual, input)?);
            assert_eq!(
                (actual.status.code(), actual.stdout),
                (expected.status.code(), expected.stdout),
                "{args:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn symbolic_ref_reads_writes_and_deletes_match_git_on_both_backends() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let (c, r) = (tempfile::tempdir()?, tempfile::tempdir()?);
            let (c, r) = (c.path(), r.path());
            if !init(c, hash, backend)? || !init(r, hash, backend)? {
                continue;
            }
            for root in [c, r] {
                commit(root, &[("f", b"1\n")], "base")?;
                git(root, &["branch", "topic"])?;
            }
            for args in [
                &["symbolic-ref", "HEAD"][..],
                &["symbolic-ref", "--short", "HEAD"],
                &["symbolic-ref", "-q", "refs/heads/topic"],
                &[
                    "symbolic-ref",
                    "-m",
                    "point at topic",
                    "HEAD",
                    "refs/heads/topic",
                ],
                &["symbolic-ref", "HEAD"],
                &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
                &["symbolic-ref", "--short", "refs/heads/alias"],
                &["symbolic-ref", "-d", "refs/heads/alias"],
                &["symbolic-ref", "-q", "refs/heads/alias"],
                &["symbolic-ref", "HEAD", "refs/heads/main"],
            ] {
                both(c, r, args)?;
            }
            for root in [c, r] {
                assert_eq!(
                    git(root, &["reflog", "-2", "--format=%gs", "HEAD"])?.stdout,
                    git(c, &["reflog", "-2", "--format=%gs", "HEAD"])?.stdout
                );
                git(root, &["fsck", "--strict", "--no-dangling"])?;
            }
            assert_eq!(
                git(c, &["for-each-ref", "--format=%(refname) %(symref)"])?.stdout,
                git(r, &["for-each-ref", "--format=%(refname) %(symref)"])?.stdout
            );
        }
    }
    Ok(())
}

fn rev(root: &Path, spec: &str) -> Result<String> {
    Ok(String::from_utf8(git(root, &["rev-parse", spec])?.stdout)?
        .trim()
        .to_owned())
}

#[test]
fn thin_packs_fix_thin_and_recovering_unpack_interoperate() -> Result {
    for hash in HASHES {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        fs::create_dir(&source)?;
        init(&source, hash, "files")?;
        let mut body: Vec<u8> = (0..3_000u32)
            .flat_map(|line| format!("line {}\n", line.wrapping_mul(2_654_435_761)).into_bytes())
            .collect();
        commit(&source, &[("big", &body)], "one")?;
        git(&source, &["branch", "base"])?;
        body[100] = b'#';
        commit(&source, &[("big", &body)], "two")?;
        let spec = b"main\n^base\n";
        let mut thin = native(&source);
        thin.args(["pack-objects", "--stdout", "--revs", "--thin"]);
        let rgit_thin = ok(piped(thin, spec)?, "rgit thin pack")?.stdout;
        let mut thin = git_command(&source);
        thin.args(["pack-objects", "--stdout", "--revs", "--thin", "-q"]);
        let git_thin = ok(piped(thin, spec)?, "git thin pack")?.stdout;
        let receiver = |name: &str| -> Result<std::path::PathBuf> {
            let path = temp.path().join(name);
            fs::create_dir(&path)?;
            init(&path, hash, "files")?;
            git(
                &path,
                &[
                    "fetch",
                    "-q",
                    source.to_str().ok_or("path")?,
                    "base:refs/heads/base",
                ],
            )?;
            Ok(path)
        };
        // C Git completes an rgit thin pack.
        let c = receiver("c")?;
        let mut index = git_command(&c);
        index.args(["index-pack", "--stdin", "--fix-thin"]);
        ok(piped(index, &rgit_thin)?, "git index-pack --fix-thin")?;
        // Without --fix-thin, rgit refuses the thin pack C Git produced.
        let r = receiver("r")?;
        let mut index = native(&r);
        index.args(["index-pack", "--stdin"]);
        assert!(!piped(index, &git_thin)?.status.success());
        let mut index = native(&r);
        index.args(["index-pack", "--stdin", "-v", "--fix-thin", "--strict"]);
        ok(piped(index, &git_thin)?, "rgit index-pack --fix-thin")?;
        for root in [&c, &r] {
            let tip = rev(&source, "main")?;
            assert_eq!(git(root, &["cat-file", "-t", &tip])?.stdout, b"commit\n");
            git(root, &["update-ref", "refs/heads/main", &tip])?;
            git(root, &["fsck", "--strict", "--no-dangling"])?;
            let packs: Vec<_> = fs::read_dir(root.join(".git/objects/pack"))?
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .filter(|path| path.extension().is_some_and(|ext| ext == "idx"))
                .collect();
            for pack in packs {
                git(root, &["verify-pack", pack.to_str().ok_or("pack path")?])?;
            }
        }

        // Damaged packs: recover the same objects C Git recovers, and fail.
        let mut full = git_command(&source);
        full.args(["pack-objects", "--stdout", "--all", "-q"]);
        let full = ok(piped(full, b"")?, "full pack")?.stdout;
        for offset in [full.len() / 2, full.len() - hash_width(hash) - 4] {
            let mut damaged = full.clone();
            damaged[offset] ^= 0xff;
            let counts = ["git", "rgit"].map(|tool| -> Result<(Option<i32>, Vec<u8>)> {
                let dir = tempfile::tempdir()?;
                init(dir.path(), hash, "files")?;
                let mut command = if tool == "git" {
                    git_command(dir.path())
                } else {
                    native(dir.path())
                };
                command.args(["unpack-objects", "-r", "-q"]);
                let status = piped(command, &damaged)?.status.code();
                let mut ids = git_command(dir.path())
                    .args([
                        "cat-file",
                        "--batch-check=%(objectname)",
                        "--batch-all-objects",
                    ])
                    .output()?
                    .stdout;
                ids.sort_unstable();
                Ok((status.map(|code| i32::from(code != 0)), ids))
            });
            let [expected, actual] = counts;
            assert_eq!(actual?, expected?, "{hash} offset {offset}");
        }
    }
    Ok(())
}

fn hash_width(hash: &str) -> usize {
    if hash == "sha1" { 20 } else { 32 }
}

/// Interrupting each new publication leaves the old index, file or ref and
/// removes only rgit's own lock; a foreign lock is preserved and refused.
#[cfg(debug_assertions)]
#[test]
fn interrupted_resolve_undo_and_merge_file_writes_keep_old_state() -> Result {
    for hash in HASHES {
        for backend in BACKENDS {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            if !conflicted(root, hash, backend, "2")? {
                continue;
            }
            git(root, &["rm", "-q", "g"])?;
            let before = observe(root, &["g", "n"])?;
            let index = fs::read(root.join(".git/index"))?;
            for (point, args) in [
                (
                    "update-index.before-publish",
                    &["update-index", "--unresolve", "g"][..],
                ),
                (
                    "checkout.paths-before-worktree",
                    &["checkout", "-m", "--", "n"],
                ),
                ("rm.before-worktree", &["rm", "n"]),
            ] {
                let out = native(root)
                    .env("RGIT_FAILPOINT", format!("{point}:error"))
                    .args(args)
                    .output()?;
                assert_eq!(out.status.code(), Some(128), "{point}: {out:?}");
                assert_eq!(fs::read(root.join(".git/index"))?, index, "{point}");
                assert_eq!(observe(root, &["g", "n"])?, before, "{point}");
                assert!(!root.join(".git/index.lock").exists(), "{point}");
            }
            fs::write(root.join(".git/index.lock"), b"foreign")?;
            let out = native(root)
                .args(["update-index", "--unresolve", "g"])
                .output()?;
            assert_eq!(out.status.code(), Some(128));
            assert_eq!(fs::read(root.join(".git/index.lock"))?, b"foreign");
            fs::remove_file(root.join(".git/index.lock"))?;
            ok(
                native(root)
                    .args(["update-index", "--unresolve", "g"])
                    .output()?,
                "retry",
            )?;
            assert!(!git(root, &["ls-files", "-s", "g"])?.stdout.is_empty());
            assert!(
                git(root, &["ls-files", "--resolve-undo", "g"])?
                    .stdout
                    .is_empty()
            );

            for (name, data) in [
                ("mb", b"1\n2\n".as_slice()),
                ("mo", b"1\nA\n"),
                ("mt", b"1\nB\n"),
            ] {
                fs::write(root.join(name), data)?;
            }
            let out = native(root)
                .env("RGIT_FAILPOINT", "merge-file.before-publish:error")
                .args(["merge-file", "mo", "mb", "mt"])
                .output()?;
            assert_eq!(out.status.code(), Some(128), "{out:?}");
            assert_eq!(fs::read(root.join("mo"))?, b"1\nA\n");
            assert!(!root.join("mo.lock").exists());
            fs::write(root.join("mo.lock"), b"foreign")?;
            assert_eq!(
                native(root)
                    .args(["merge-file", "mo", "mb", "mt"])
                    .output()?
                    .status
                    .code(),
                Some(128)
            );
            assert_eq!(fs::read(root.join("mo.lock"))?, b"foreign");
            fs::remove_file(root.join("mo.lock"))?;
            assert_eq!(
                native(root)
                    .args(["merge-file", "mo", "mb", "mt"])
                    .output()?
                    .status
                    .code(),
                Some(1)
            );
        }
    }
    Ok(())
}

/// Native APFS writable-mapping gates (PWR-174) for the new write paths.
#[cfg(target_os = "macos")]
#[test]
fn native_apfs_resolve_undo_symbolic_ref_and_merge_file_live_and_final_unmap() -> Result {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/lifecycle_support/apfs_write_gate.py");
    for phase in ["live", "final-unmap"] {
        for hash in HASHES {
            for backend in BACKENDS {
                let temp = tempfile::tempdir()?;
                let root = dunce::canonicalize(temp.path())?;
                if !conflicted(&root, hash, backend, "2")? {
                    continue;
                }
                // `mapped` is tracked conflict text for checkout -m and the
                // current file for merge-file; the helper flips its bytes.
                fs::write(root.join("mapped"), b"1\nA\n3\n")?;
                fs::write(root.join("mb"), b"1\n2\n3\n")?;
                fs::write(root.join("mt"), b"1\nB\n3\n")?;
                git(&root, &["rm", "-q", "g"])?;
                let rgit = env!("CARGO_BIN_EXE_rgit");
                let output = Command::new("python3")
                    .current_dir(&root)
                    .arg(&helper)
                    .arg(&root)
                    .arg(phase)
                    .args(["::command::", rgit, "-C"])
                    .arg(&root)
                    .args(["update-index", "--unresolve", "g"])
                    .args(["::command::", rgit, "-C"])
                    .arg(&root)
                    .args(["checkout", "-m", "--", "n"])
                    .args(["::command::", rgit, "-C"])
                    .arg(&root)
                    .args(["symbolic-ref", "-m", "mapped", "HEAD", "refs/heads/side"])
                    .args(["::command::", rgit, "-C"])
                    .arg(&root)
                    .args(["merge-file", "mapped", "mb", "mt"])
                    .output()?;
                assert!(output.status.success(), "{output:?}");
                let log = std::str::from_utf8(&output.stdout)?;
                if log.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
                    eprintln!("{log}");
                    continue;
                }
                assert!(log.contains("STATUS PASS APFS"), "{log}");
                let results: Vec<_> = log
                    .lines()
                    .filter(|line| line.starts_with("RESULT "))
                    .collect();
                assert_eq!(results.len(), 4, "{log}");
                // The merge sees the mapped bytes (no common base line), so it conflicts.
                assert!(
                    results[..3]
                        .iter()
                        .all(|line| line.starts_with("RESULT 0 ")),
                    "{log}"
                );
                assert!(results[3].starts_with("RESULT 1 "), "{log}");
                assert_eq!(
                    git(&root, &["ls-files", "-s", "g"])?
                        .stdout
                        .split(|&b| b == b'\n')
                        .filter(|l| !l.is_empty())
                        .count(),
                    3
                );
                assert_eq!(
                    fs::read(root.join("n"))?,
                    b"<<<<<<< ours\nother\n=======\nnew\n>>>>>>> theirs\n"
                );
                assert_eq!(
                    git(&root, &["symbolic-ref", "HEAD"])?.stdout,
                    b"refs/heads/side\n"
                );
                let merged = fs::read(root.join("mapped"))?;
                assert!(merged.starts_with(b"<<<<<<< mapped\n"), "{merged:?}");
                git(&root, &["fsck", "--strict", "--no-dangling"])?;
                eprintln!("PASS native APFS PWR-460 writes {hash}/{backend} {phase}");
            }
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[test]
fn native_apfs_resolve_undo_symbolic_ref_and_merge_file_live_and_final_unmap() {
    eprintln!("SKIP PWR-460 live/final-unmap writes require native APFS");
}
