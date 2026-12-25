//! PWR-917. Hunk headings for the built-in `diff` attribute drivers.
//!
//! The corpus under `rgit-core/src/diff_options/funcname_corpus/` holds the
//! black-box probes that the matchers were derived from. Each test here
//! replays probes through both tools and compares raw bytes. Git runs in the
//! C locale, where its expressions match bytes as rgit's matchers do.
use crate::support::{Result, git, git_command, rgit};
use std::{fs, path::Path};
use tempfile::{TempDir, tempdir};

macro_rules! corpus {
    ($($name:literal),* $(,)?) => {
        [$((
            $name,
            include_str!(concat!(
                "../../rgit-core/src/diff_options/funcname_corpus/",
                $name,
                ".txt"
            )),
        )),*]
    };
}

/// One probe per line: the candidate, then a tab and the heading that Git
/// 2.56.0 printed for it. Only the candidates are used here. These are
/// all the driver names that gitattributes(5) lists.
const CORPUS: [(&str, &str); 26] = corpus![
    "ada", "bash", "bibtex", "cpp", "csharp", "css", "dts", "elixir", "fortran", "fountain",
    "golang", "html", "java", "kotlin", "markdown", "matlab", "objc", "pascal", "perl", "php",
    "python", "ruby", "rust", "scheme", "swift", "tex",
];

/// A function, a label that only the default rule selects, then a change.
const SOURCE: &str = "static int outer(void)\n{\nlabel:\n\n\n\n\nold\n}\n";

fn unescape(text: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut rest = text.as_bytes();
    while let [first, tail @ ..] = rest {
        rest = tail;
        if *first != b'\\' {
            bytes.push(*first);
            continue;
        }
        let (byte, tail) = match rest {
            [b'\\', tail @ ..] => (b'\\', tail),
            [b't', tail @ ..] => (b'\t', tail),
            [b'r', tail @ ..] => (b'\r', tail),
            [b's', tail @ ..] => (b' ', tail),
            [b'x', high, low, tail @ ..] => {
                let digit = |byte: &u8| match byte {
                    b'0'..=b'9' => byte - b'0',
                    b'a'..=b'f' => byte - b'a' + 10,
                    _ => panic!("bad escape in {text:?}"),
                };
                (digit(high) << 4 | digit(low), tail)
            }
            _ => panic!("bad escape in {text:?}"),
        };
        bytes.push(byte);
        rest = tail;
    }
    bytes
}

/// Each candidate, then enough blank lines to keep it out of the context
/// of the changed line that follows. No rule selects `%` or a blank line.
fn probes<'a>(candidates: impl IntoIterator<Item = &'a [u8]>, state: &str) -> Vec<u8> {
    let mut text = Vec::new();
    for (index, candidate) in candidates.into_iter().enumerate() {
        text.extend_from_slice(candidate);
        text.extend_from_slice(b"\n\n\n\n\n\n\n\n\n");
        text.extend_from_slice(format!("%{index} {state}\n").as_bytes());
    }
    text
}

fn repository() -> Result<TempDir> {
    let dir = tempdir()?;
    git(dir.path(), &["init", "-b", "main"])?;
    git(dir.path(), &["config", "core.autocrlf", "false"])?;
    Ok(dir)
}

fn commit(root: &Path, subject: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-m", subject])?;
    Ok(())
}

/// Two commits (`one`, `two`) and an unstaged edit of `f.x` and `sub/g.x`.
fn history() -> Result<TempDir> {
    let dir = repository()?;
    let root = dir.path();
    fs::create_dir(root.join("sub"))?;
    for (state, tag) in [("old", Some("one")), ("new", Some("two")), ("last", None)] {
        for path in ["f.x", "sub/g.x"] {
            fs::write(root.join(path), SOURCE.replace("old", state))?;
        }
        if let Some(tag) = tag {
            commit(root, tag)?;
            git(root, &["tag", tag])?;
        }
    }
    Ok(dir)
}

/// Run both tools, require the same bytes, and return each hunk's heading.
fn headings(root: &Path, args: &[&str]) -> Result<Vec<String>> {
    let expected = git_command(root).env("LC_ALL", "C").args(args).output()?;
    let actual = rgit(root, args)?;
    assert_eq!(
        (actual.status.code(), expected.status.code()),
        (Some(0), Some(0)),
        "{args:?}\ngit {expected:?}\nrgit {actual:?}"
    );
    assert_eq!(actual.stderr, expected.stderr, "{args:?}");
    assert!(
        actual.stdout == expected.stdout,
        "{args:?}\ngit {}\nrgit {}",
        String::from_utf8_lossy(&expected.stdout),
        String::from_utf8_lossy(&actual.stdout)
    );
    Ok(hunk_headings(&actual.stdout))
}

fn hunk_headings(patch: &[u8]) -> Vec<String> {
    patch
        .split(|&byte| byte == b'\n')
        .filter(|line| line.starts_with(b"@@ "))
        .map(|line| {
            let line = String::from_utf8_lossy(line);
            let (_, heading) = line[3..].split_once("@@").unwrap_or_default();
            heading.to_owned()
        })
        .collect()
}

/// The corpus was recorded from Git 2.56.0. Git 2.54.0 gives the same
/// answers except for `scheme`, and it has no `swift` driver. Older
/// releases were not checked, and some have other rules.
fn recorded(root: &Path) -> Result<Vec<(&'static str, &'static str)>> {
    let output = git(root, &["--version"])?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let mut parts = text
        .trim_start_matches("git version ")
        .split('.')
        .map(|part| part.parse::<u32>().ok());
    let version = (parts.next().flatten(), parts.next().flatten());
    let drivers: Vec<_> = CORPUS
        .into_iter()
        .filter(|(name, _)| {
            let since = if matches!(*name, "scheme" | "swift") {
                56
            } else {
                54
            };
            version >= (Some(2), Some(since))
        })
        .collect();
    if drivers.len() < CORPUS.len() {
        let skipped = CORPUS.len() - drivers.len();
        eprintln!(
            "skip: {} predates the recorded rules of {skipped} drivers",
            text.trim()
        );
    }
    Ok(drivers)
}

#[test]
fn corpus_headings_match_git() -> Result {
    let dir = repository()?;
    let root = dir.path();
    let drivers = recorded(root)?;
    if drivers.is_empty() {
        return Ok(());
    }
    let write = |state: &str| -> Result {
        for (name, corpus) in &drivers {
            let candidates: Vec<Vec<u8>> = corpus
                .lines()
                .map(|row| unescape(row.split_once('\t').map_or(row, |(line, _)| line)))
                .collect();
            fs::write(
                root.join(format!("probe.{name}")),
                probes(candidates.iter().map(Vec::as_slice), state),
            )?;
        }
        Ok(())
    };
    let attributes: String = drivers
        .iter()
        .map(|(name, _)| format!("probe.{name} diff={name}\n"))
        .collect();
    fs::write(root.join(".gitattributes"), attributes)?;
    write("old")?;
    commit(root, "old")?;
    write("new")?;
    let probes: usize = drivers
        .iter()
        .map(|(_, corpus)| corpus.lines().count())
        .sum();
    for args in [&["diff", "-U0"][..], &["diff"]] {
        let shown = headings(root, args)?;
        assert_eq!(shown.len(), probes, "{args:?}");
        let named = shown.iter().filter(|heading| !heading.is_empty()).count();
        assert!(named > probes * 9 / 10, "{args:?}: {named} of {probes}");
    }
    commit(root, "new")?;
    for args in [
        &["diff", "-U0", "HEAD~1", "HEAD"][..],
        &["diff", "HEAD~1", "HEAD"],
    ] {
        assert_eq!(headings(root, args)?.len(), probes, "{args:?}");
    }
    Ok(())
}

#[test]
fn configured_driver_replaces_builtin() -> Result {
    let dir = repository()?;
    let root = dir.path();
    fs::write(root.join(".gitattributes"), "*.c diff=cpp\n")?;
    fs::write(root.join("a.c"), SOURCE)?;
    commit(root, "old")?;
    fs::write(root.join("a.c"), SOURCE.replace("old", "new"))?;
    let builtin = [" static int outer(void)"];
    assert_eq!(headings(root, &["diff", "-U0"])?, builtin);
    assert_eq!(headings(root, &["diff"])?, builtin);
    // Other keys of the same driver leave its built-in headings alone.
    git(root, &["config", "diff.cpp.wordRegex", "[a-z]+"])?;
    git(root, &["config", "diff.cpp.binary", "false"])?;
    assert_eq!(headings(root, &["diff", "-U0"])?, builtin);
    git(root, &["config", "diff.cpp.xfuncname", "^label"])?;
    assert_eq!(headings(root, &["diff", "-U0"])?, [" label"]);
    assert_eq!(headings(root, &["diff"])?, [" label"]);
    // A configured expression that selects nothing does not fall back.
    git(root, &["config", "diff.cpp.xfuncname", "^nothing"])?;
    assert_eq!(headings(root, &["diff", "-U0"])?, [""]);
    git(root, &["config", "--unset", "diff.cpp.xfuncname"])?;
    git(root, &["config", "diff.cpp.funcname", "^lab"])?;
    assert_eq!(headings(root, &["diff", "-U0"])?, [" lab"]);
    git(root, &["config", "--unset", "diff.cpp.funcname"])?;
    assert_eq!(headings(root, &["diff", "-U0"])?, builtin);
    Ok(())
}

#[test]
fn other_driver_names_keep_the_default_rule() -> Result {
    let dir = repository()?;
    let root = dir.path();
    fs::write(root.join("a.x"), SOURCE)?;
    commit(root, "old")?;
    fs::write(root.join("a.x"), SOURCE.replace("old", "new"))?;
    let default = [" label:"];
    assert_eq!(headings(root, &["diff", "-U0"])?, default);
    // Names are case-sensitive, and a bare or reset attribute names nothing.
    for attribute in [
        "diff=CPP",
        "diff=Rust",
        "diff=c",
        "diff=nosuch",
        "diff",
        "!diff",
    ] {
        fs::write(root.join(".gitattributes"), format!("*.x {attribute}\n"))?;
        assert_eq!(headings(root, &["diff", "-U0"])?, default, "{attribute}");
    }
    fs::write(root.join(".gitattributes"), "*.x diff=cpp\n")?;
    assert_eq!(
        headings(root, &["diff", "-U0"])?,
        [" static int outer(void)"]
    );
    Ok(())
}

#[test]
fn heading_text_is_clipped_like_git() -> Result {
    let dir = repository()?;
    let root = dir.path();
    let wide = "a".repeat(100).into_bytes();
    let mut gap = "b".repeat(70).into_bytes();
    gap.extend_from_slice(b"                    c");
    // A two-byte character that ends at, and one that straddles, byte 80.
    let fits = [&b"d"[..], &[b'd'; 77], "\u{e9}".as_bytes(), b"dd"].concat();
    let split = [&b"e"[..], &[b'e'; 78], "\u{e9}".as_bytes(), b"ee"].concat();
    let candidates: Vec<&[u8]> = vec![
        &wide,
        &gap,
        &fits,
        &split,
        b"blank \t ",
        b"feed\x0c ",
        b"tab\x0b",
        b"dos(void)\r",
        b"twice(void)\r\r",
        b"lone\xe9 tail",
        b"pair\xc3\xa9 tail",
        b"overlong\xc0\xaf tail",
        b"overlong\xe0\x80\xaf tail",
        b"surrogate\xed\xa0\x80 tail",
        b"beyond\xf4\x90\x80\x80 tail",
        b"five\xf8\x88\x80\x80\x80 tail",
        b"short\xf0\x9f\x98",
        b"fffe\xef\xbf\xbe tail",
        b"ffff\xef\xbf\xbf tail",
        b"fffd\xef\xbf\xbd tail",
        b"fdd0\xef\xb7\x90 tail",
        b"plane\xf0\x9f\xbf\xbe tail",
        b"last\xf4\x8f\xbf\xbf tail",
        b"face\xf0\x9f\x98\x80 tail",
    ];
    fs::write(root.join(".gitattributes"), "*.c diff=cpp\n")?;
    for path in ["plain", "source.c"] {
        fs::write(root.join(path), probes(candidates.iter().copied(), "old"))?;
    }
    commit(root, "old")?;
    for path in ["plain", "source.c"] {
        fs::write(root.join(path), probes(candidates.iter().copied(), "new"))?;
    }
    for args in [&["diff", "-U0"][..], &["diff"]] {
        let shown = headings(root, args)?;
        assert_eq!(shown.len(), 2 * candidates.len(), "{args:?}");
        for shown in shown.chunks(candidates.len()) {
            assert_eq!(shown[0], format!(" {}", "a".repeat(80)));
            assert_eq!(shown[1], format!(" {}", "b".repeat(70)));
            assert_eq!(shown[3], format!(" {}", "e".repeat(79)));
            assert_eq!(shown[4], " blank");
            assert_eq!(shown[7], " dos(void)");
            assert_eq!(shown[9], " lone");
        }
    }
    // A selected line that shows nothing still ends the search. Blanks
    // leave no separator, and malformed text leaves the separator alone.
    fs::write(
        root.join(".gitattributes"),
        "*.c diff=cpp\nplain diff=gap\n",
    )?;
    git(
        root,
        &["config", "diff.gap.xfuncname", "^(stop|  |.*mark)$"],
    )?;
    let gap = |state: &str| {
        let filler = "\n".repeat(8);
        [
            b"stop\n\n\n  ".as_slice(),
            format!("{filler}first {state}\n").as_bytes(),
            b"\xe9mark",
            format!("{filler}second {state}\n").as_bytes(),
        ]
        .concat()
    };
    fs::write(root.join("plain"), gap("old"))?;
    commit(root, "gap")?;
    fs::write(root.join("plain"), gap("new"))?;
    assert_eq!(headings(root, &["diff", "-U0", "--", "plain"])?, ["", " "]);
    assert_eq!(headings(root, &["diff", "--", "plain"])?, ["", " "]);
    Ok(())
}

#[test]
fn attribute_sources_match_git() -> Result {
    let dir = history()?;
    let root = dir.path();
    let (cpp, default) = (" static int outer(void)", " label:");
    let trees: &[&str] = &["diff", "-U0", "one", "two"];
    let indexed: [&[&str]; 4] = [
        &["diff", "-U0", "--", "f.x", "sub/g.x"],
        &["diff", "-U0", "--cached", "one", "--", "f.x", "sub/g.x"],
        &["diff", "-U0", "one", "--", "f.x", "sub/g.x"],
        &["diff", "one", "--", "f.x", "sub/g.x"],
    ];
    let check = |trees_expected: [&str; 2], index_expected: [&str; 2], case: &str| -> Result {
        assert_eq!(headings(root, trees)?, trees_expected, "{case}: {trees:?}");
        for args in indexed {
            assert_eq!(headings(root, args)?, index_expected, "{case}: {args:?}");
        }
        Ok(())
    };
    check([default; 2], [default; 2], "no attributes")?;

    // An untracked file in the worktree applies to every comparison.
    fs::write(root.join(".gitattributes"), "*.x diff=cpp\n")?;
    check([cpp; 2], [cpp; 2], "worktree file")?;
    fs::write(root.join("sub/.gitattributes"), "g.x !diff\n")?;
    check([cpp, default], [cpp, default], "nested worktree file")?;
    fs::remove_file(root.join(".gitattributes"))?;
    fs::write(root.join("sub/.gitattributes"), "*.x diff=cpp\n")?;
    check([default, cpp], [default, cpp], "only nested")?;
    fs::remove_file(root.join("sub/.gitattributes"))?;

    fs::write(root.join(".git/info/attributes"), "*.x diff=cpp\n")?;
    check([cpp; 2], [cpp; 2], "info/attributes")?;
    fs::write(root.join(".gitattributes"), "*.x !diff\n")?;
    check([cpp; 2], [cpp; 2], "info/attributes wins")?;
    fs::remove_file(root.join(".git/info/attributes"))?;
    fs::remove_file(root.join(".gitattributes"))?;

    // Index rows stand in for missing worktree files, but only for a
    // comparison that reads the index.
    for path in [".gitattributes", "sub/.gitattributes"] {
        fs::write(root.join(path), "*.x diff=cpp\n")?;
    }
    git(root, &["add", "--", ".gitattributes", "sub/.gitattributes"])?;
    fs::remove_file(root.join(".gitattributes"))?;
    fs::remove_file(root.join("sub/.gitattributes"))?;
    check([default; 2], [cpp; 2], "index only")?;
    fs::write(root.join(".gitattributes"), "*.x !diff\n")?;
    check([default, default], [default, cpp], "worktree over index")?;
    fs::remove_file(root.join(".gitattributes"))?;

    // Files that exist only in a commit apply to nothing.
    git(root, &["commit", "-m", "attributes"])?;
    git(
        root,
        &[
            "rm",
            "--cached",
            "--",
            ".gitattributes",
            "sub/.gitattributes",
        ],
    )?;
    check([default; 2], [default; 2], "commit only")?;
    Ok(())
}

/// An attribute file only chooses the heading text. One that cannot be read
/// holds no rules. Git also warns about some of them, so only the output is
/// compared.
#[test]
fn unreadable_attribute_sources_keep_the_patch() -> Result {
    let dir = history()?;
    let root = dir.path();
    let trees: &[&str] = &["diff", "-U0", "one", "two"];
    let cached: &[&str] = &["diff", "-U0", "--cached", "one", "--", "f.x", "sub/g.x"];
    let check = |commands: &[&[&str]], case: &str| -> Result {
        for args in commands {
            let expected = git_command(root).env("LC_ALL", "C").args(*args).output()?;
            let actual = rgit(root, args)?;
            assert_eq!(expected.status.code(), Some(0), "{case}: {expected:?}");
            assert_eq!(actual.status.code(), Some(0), "{case}: {actual:?}");
            assert_eq!(hunk_headings(&actual.stdout), [" label:"; 2], "{case}");
            assert!(actual.stdout == expected.stdout, "{case}: {args:?}");
        }
        Ok(())
    };
    let attributes = root.join(".gitattributes");
    fs::create_dir(&attributes)?;
    check(&[trees, cached], "directory")?;
    fs::remove_dir(&attributes)?;

    // A setting that headings do not consult must not fail them either.
    git(root, &["config", "core.attributesFile", "absent"])?;
    check(&[trees], "core.attributesFile")?;
    git(root, &["config", "--unset", "core.attributesFile"])?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        fs::write(root.join("rules"), "*.x diff=cpp\n")?;
        symlink("rules", &attributes)?;
        check(&[trees, cached], "symbolic link")?;
        fs::remove_file(&attributes)?;

        let info = root.join(".git/info/attributes");
        fs::create_dir_all(root.join(".git/info"))?;
        symlink("absent", &info)?;
        check(&[trees], "dangling info/attributes")?;
        fs::remove_file(&info)?;

        fs::rename(root.join("sub"), root.join("moved"))?;
        symlink("moved", root.join("sub"))?;
        check(&[trees], "linked directory")?;
    }
    Ok(())
}

#[test]
fn bare_repository_reads_only_info_attributes() -> Result {
    let dir = history()?;
    let root = dir.path();
    fs::write(root.join(".gitattributes"), "*.x diff=cpp\n")?;
    git(root, &["add", "--", ".gitattributes"])?;
    git(root, &["commit", "-m", "attributes"])?;
    git(root, &["clone", "--bare", ".", "bare.git"])?;
    let bare = root.join("bare.git");
    let args: &[&str] = &["diff", "-U0", "one", "two"];
    assert_eq!(headings(&bare, args)?, [" label:"; 2]);
    fs::create_dir_all(bare.join("info"))?;
    fs::write(bare.join("info/attributes"), "f.x diff=cpp\n")?;
    assert_eq!(
        headings(&bare, args)?,
        [" static int outer(void)", " label:"]
    );
    Ok(())
}
