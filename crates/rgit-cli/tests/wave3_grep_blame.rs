//! Independent C Git comparisons for committed objects and displayed fields.
use std::{fs, path::Path};

use crate::support::{Result, git, git_command, rgit};

fn compare(root: &Path, args: &[&str]) -> Result {
    let expected = git_command(root).args(args).output()?;
    let actual = rgit(root, args)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?}: {actual:?} vs {expected:?}"
    );
    assert_eq!(actual.stderr, expected.stderr, "{args:?}");
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    Ok(())
}

#[test]
fn blame_visible_authors_dates_and_abbreviations() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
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
        let mut lines: Vec<_> = (1..=102).map(|n| format!("line {n}\n")).collect();
        for (idx, email, stamp) in [
            (1, "m@ex.org", "1500000000 +0230"),
            (0, "first.person@example.org", "1598540080 -0500"),
            (
                99,
                "longest.address.outside.range@example.org",
                "1700000000 +0000",
            ),
        ] {
            lines[idx] = format!("edited {idx}\n");
            fs::write(root.join("page"), lines.concat())?;
            git(root, &["add", "page"])?;
            assert!(
                git_command(root)
                    .env("GIT_AUTHOR_DATE", stamp)
                    .env("GIT_AUTHOR_EMAIL", email)
                    .args(["commit", "-qm", email])
                    .status()?
                    .success()
            );
        }
        for flags in [
            "-e",
            "-t",
            "-e -t",
            "-e -t -l",
            "-s",
            "-e -t --root",
            "-e -t -n -b",
        ] {
            for range in ["1,9", "1,25", "99,101"] {
                let mut args = vec!["blame"];
                args.extend(flags.split_whitespace());
                args.extend(["-L", range, "HEAD", "--", "page"]);
                compare(root, &args)?;
            }
        }
        for abbrev in [
            "core.abbrev=13",
            "core.abbrev=no",
            "core.abbrev=false",
            "core.abbrev=OFF",
        ] {
            for range in ["1,1", "1,25"] {
                compare(
                    root,
                    &[
                        "-c", abbrev, "blame", "-e", "-t", "-L", range, "HEAD", "--", "page",
                    ],
                )?;
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn blame_introduced_and_renamed_symlink_in_packed_history() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"])?;
    git(root, &["commit", "--allow-empty", "-qm", "base"])?;
    std::os::unix::fs::symlink("missing", root.join("link"))?;
    git(root, &["add", "link"])?;
    git(root, &["commit", "-qm", "add"])?;
    git(root, &["mv", "link", "moved"])?;
    git(root, &["commit", "-qm", "rename"])?;
    git(root, &["repack", "-adq"])?;
    git(
        root,
        &["commit-graph", "write", "--reachable", "--changed-paths"],
    )?;
    for (rev, path) in [("HEAD^", "link"), ("HEAD", "moved")] {
        compare(root, &["blame", "--porcelain", rev, "--", path])?;
    }
    Ok(())
}

fn fixture() -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    fs::write(root.join("one"),b"note\nstatic inline void f()\ninline\nstatic only\nplain\nlast\nEXPORT_SYMBOL_GPL(a) EXPORT_SYMBOL(two)\n")?;
    fs::write(root.join("two"), b"static static\nother\n")?;
    fs::write(root.join("re"),b"Abab abb abc abc, 123 xx\nfoo foo Foo foo\nEXPORT_SYMBOL_GPL(x) EXPORT_SYMBOL_GPL(y)\nzzz\n")?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "fixture"])?;
    Ok(dir)
}

#[test]
fn grep_ordered_operators_context_and_substrings() -> Result {
    let dir = fixture()?;
    let root = dir.path();
    for flags in [
        "-n -e static --and -e inline",
        "-n --column -e static --and --not -e inline",
        "-n -e plain --or -e static --and -e inline",
        "-n ( -e inline -e plain ) --and --not -e static",
        "-n --not ( -e inline --or -e static )",
        "-n --not --not -e static",
        "--threads=2 --all-match -e inline -e plain",
        "-n --all-match -e static --and -e inline -e plain",
        "--all-match -n -v -e inline -e static",
        "--all-match -L -e inline -e static",
        "-n -A1 -B1 -e inline --and --not -e static",
        "-nC1 --not -e plain --and -e static",
        "-on --column -e static --and -e inline",
        "-on --column -e stat -e static",
        "-n --only-matching --break --heading -e static -e inline",
        "-no --column -v -e static",
        "-o -c -e static -e inline",
        "-o -l -e inline --and -e static",
        "-o -L -e inline --and -e static",
        "-o -n EXPORT_SYMBOL[_A-Z]*",
        "-o -n --column -E EXPORT(_[A-Z]+)+",
        "-o -n --column -F -i STATIC",
        "-o -n --column -w static",
        "-hon --column static",
        "-Ho -n static",
        "-ho -c static",
        "-o -n ^",
        "-o -n --column -C1 -e static --and -e inline",
        "-n --column -C1 -e inline --and --not -e static",
        "-o -n --heading --break s*",
        "-o -n --column -C1 s*",
        "-o -n s*",
        "-o --column -e ^ -e static",
        "-o -n --not -e static",
        "-o -n -F -e (",
        "-o -n -F -e --and",
    ] {
        let mut args = vec!["grep"];
        args.extend(flags.split_whitespace());
        args.extend(["HEAD", "--", "one", "two"]);
        compare(root, &args)?;
    }
    for source in [vec![], vec!["--cached"], vec!["--no-index"]] {
        let mut args = vec!["grep"];
        args.extend(source);
        args.extend([
            "-n", "-o", "--column", "-e", "inline", "--and", "-e", "static", "--", "one",
        ]);
        compare(root, &args)?;
    }
    Ok(())
}

#[test]
fn grep_perl_assertions_backrefs_and_priority() -> Result {
    let dir = fixture()?;
    let root = dir.path();
    let probe = git_command(root)
        .args(["grep", "-P", "(?=abc)", "--", "re"])
        .output()?;
    let pcre = probe.status.success();
    if !pcre {
        assert!(
            String::from_utf8_lossy(&probe.stderr).contains("Perl-compatible"),
            "{probe:?}"
        );
        eprintln!("C Git lacks PCRE, checking pinned match bytes");
    }
    for (pattern, expected) in [
        (r"(?<=EXPORT_SYMBOL_)GPL", "GPL GPL"),
        (r"(?<![a-z])abc", "abc abc"),
        (r"EXPORT_SYMBOL(?=_GPL)", "EXPORT_SYMBOL EXPORT_SYMBOL"),
        (r"foo(?! foo)", "foo foo"),
        (r"\b(\w+)\s+\1\b", "abc~abc foo~foo"),
        (r"(?i)\b(foo)\s+\1\b", "foo~foo Foo~foo"),
        (r"(?i)FO(?-i)o", "foo foo Foo foo"),
        (r"(?i:ab)ab", "Abab"),
        (r"a.+?c", "ab~abb~abc abc"),
        (r"a.*?c", "ab~abb~abc abc"),
        (r"a??bc", "abc abc"),
        (r"\d{1,3}?", "1 2 3"),
        (r"a|abc", "a a a a"),
        (r"(?=(abc))\1", "abc abc"),
        (r"(?<=\d{2})\d", "3"),
        (r"(?=abc)", ""),
    ] {
        let args = ["grep", "--perl-regexp", "-o", pattern, "HEAD", "--", "re"];
        let result = rgit(root, &args)?;
        assert_eq!(result.status.code(), Some(0), "{args:?}: {result:?}");
        let output = expected
            .split_whitespace()
            .map(|s| format!("HEAD:re:{}\n", s.replace('~', " ")))
            .collect::<String>();
        assert_eq!(String::from_utf8(result.stdout)?, output, "{pattern}");
        if pcre {
            compare(root, &args)?;
            compare(
                root,
                &["grep", "-P", "-in", "--column", pattern, "--", "re"],
            )?;
        }
    }
    if pcre {
        for other in [
            r"(?<=a)b",
            r"(?<!a)b",
            r"\bb",
            r"\Ab",
            r"(?<=b)c",
            r"(?<!a)b.*c",
        ] {
            compare(
                root,
                &["grep", "-P", "-no", "-e", "a", "-e", other, "--", "re"],
            )?;
        }
        compare(
            root,
            &[
                "grep",
                "-P",
                "-n",
                "-e",
                r"(?<=EXPORT_SYMBOL_)GPL",
                "--and",
                "--not",
                "-e",
                r"\(two\)",
                "--",
                "one",
                "re",
            ],
        )?;
    }
    for pat in [r"(?R)", r"(?C1)", r"(?<=a*)b", r"(?:a{4096}){4096}"] {
        let out = rgit(root, &["grep", "-P", pat])?;
        assert_eq!(out.status.code(), Some(128), "{pat}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("unsupported capability"));
    }
    Ok(())
}

#[test]
fn clustered_patterns_and_perl_capture_state() -> Result {
    let dir = fixture()?;
    let root = dir.path();
    fs::write(root.join("patterns"), "aba\nab\na\naa\na{,2}\nß\nS\n(\n)\n")?;
    git(root, &["add", "patterns"])?;
    for flag in ["-Fe", "-nFe"] {
        for literal in ["(", ")"] {
            compare(root, &["grep", flag, literal, "--", "patterns"])?;
        }
    }
    for (flag, pattern, expected) in [
        ("-P", r"^(a|b\1){2}$", "patterns:aba\npatterns:aa\n"),
        ("-P", r"^a{,2}$", "patterns:a\npatterns:aa\n"),
        ("-Pi", r"^[A-Z]$", "patterns:a\npatterns:S\n"),
    ] {
        let args = ["grep", flag, pattern, "--", "patterns"];
        let actual = rgit(root, &args)?;
        assert!(actual.status.success(), "{actual:?}");
        assert_eq!(String::from_utf8(actual.stdout)?, expected);
        let reference = git_command(root).args(args).output()?;
        if String::from_utf8_lossy(&reference.stderr).contains("Perl-compatible")
            || pattern == "^a{,2}$" && reference.stdout == b"patterns:a{,2}\n"
        {
            eprintln!("Installed Git lacks this PCRE2 feature, checked pinned bytes for {pattern}");
        } else {
            compare(root, &args)?;
        }
    }
    Ok(())
}
