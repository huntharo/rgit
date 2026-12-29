//! Black-box history pattern and exhaustive rename limit comparisons.
use crate::support::{Result, git, git_command, rgit};
use std::{fs, path::Path};

fn compare(root: &Path, args: &[&str]) -> Result {
    let expected = git_command(root).args(args).env("LC_ALL", "C").output()?;
    let actual = rgit(root, args)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?}: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    assert_eq!(
        String::from_utf8_lossy(&actual.stderr),
        String::from_utf8_lossy(&expected.stderr),
        "{args:?}"
    );
    Ok(())
}

#[test]
fn history_patterns_choose_the_last_engine_before_pagination() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-b", "main", "--object-format", hash])?;
        for message in [
            "fix the parser",
            "Revert a patch",
            "(fix|revert)",
            "unrelated",
            "fix 123",
        ] {
            git(root, &["commit", "--allow-empty", "-m", message])?;
        }
        for cmd in ["log", "rev-list", "show"] {
            for flags in [
                &["-E"][..],
                &["--extended-regexp", "--regexp-ignore-case"],
                &["-E", "-F"],
                &["--fixed-strings", "-E", "-i"],
                &["-P", "-E", "-F", "-E"],
                &["--perl-regexp", "-F"],
                &["-E", "--basic-regexp"],
                &["-E", "-P", "--basic-regexp", "-i"],
            ] {
                let mut args = vec![cmd];
                args.extend_from_slice(flags);
                args.extend(["--grep=(fix|revert)", "-n", "3"]);
                if cmd != "rev-list" {
                    args.extend(["-s", "--format=%s"]);
                }
                args.push("HEAD");
                compare(root, &args)?;
            }
            compare(root, &[cmd, "-E", "-P", "--grep=fix", "HEAD"])?;
            // PCRE is optional in C Git. Check its exact refusal where available.
            let perl = [cmd, "-E", "-P", "--grep=(fix|revert)", "HEAD"];
            if !git_command(root).args(perl).output()?.status.success() {
                compare(root, &perl)?;
            }
        }
        // Distribution of seven binary choices fits the bound exactly.
        let at_limit = format!("--grep={}", "(a|b)".repeat(7));
        compare(root, &["log", "-E", &at_limit, "--format=%s"])?;
        let oversized = format!("{at_limit}(a|b)");
        for unsupported in [
            &["log", "-E", &oversized][..],
            &["log", "-E", "--grep=(fix|revert)+"],
            &[
                "log",
                "-E",
                "--all-match",
                "--grep=(fix|revert)",
                "--grep=123",
            ],
        ] {
            let out = rgit(root, unsupported)?;
            assert_eq!(out.status.code(), Some(128), "{unsupported:?}");
            assert!(out.stdout.is_empty() && !out.stderr.is_empty(), "{out:?}");
        }
        compare(root, &["log", "-E", "--grep=^fix( 123)?$", "--format=%s"])?;
        for args in [
            &[
                "show",
                "-s",
                "-E",
                "--grep=^(fix|revert) [0-9]+$",
                "--format=%s",
                "HEAD",
                "HEAD~",
            ][..],
            &["show", "-s", "-E", "--grep=^revert", "--format=%s", "HEAD"],
            &["log", "-E", "--grep=(fix|revert)", "-n", "100", "--oneline"],
            &["log", "-E", "--grep=^fix [0-9]{2,4}$", "--format=%s"],
            &[
                "rev-list",
                "-E",
                "--grep=^(fix|revert) [[:digit:]]{3}$",
                "HEAD",
            ],
            &[
                "log",
                "-E",
                "--grep=^(fix|revert)",
                "-i",
                "--skip=1",
                "-n",
                "1",
                "--format=%s",
            ],
            &[
                "rev-list",
                "-E",
                "--author=^(Test|Other)",
                "--grep=(fix|revert)",
                "HEAD",
            ],
        ] {
            compare(root, args)?;
        }
    }
    Ok(())
}

fn rename_fixture(hash: &str, destinations: usize) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main", "--object-format", hash])?;
    fs::create_dir(root.join("before"))?;
    fs::write(root.join("before/exact"), "identical\n")?;
    fs::write(
        root.join("before/source"),
        "shared data for inexact matching\nold\n",
    )?;
    fs::write(
        root.join("before/same"),
        "a unique basename also gets an early match\nold\n",
    )?;
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "before"])?;
    git(root, &["rm", "-qr", "before"])?;
    fs::create_dir(root.join("after"))?;
    fs::write(root.join("after/moved"), "identical\n")?;
    fs::write(
        root.join("after/target"),
        "shared data for inexact matching\nnew\n",
    )?;
    fs::write(
        root.join("after/same"),
        "a unique basename also gets an early match\nnew\n",
    )?;
    for i in 1..destinations {
        fs::write(
            root.join(format!("after/other-{i}")),
            format!("unrelated {i}\n"),
        )?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-m", "after"])?;
    Ok(dir)
}

#[test]
fn limit_uses_residual_matrix_and_warns_only_when_exhaustive_search_is_skipped() -> Result {
    for hash in ["sha1", "sha256"] {
        for destinations in [4, 5] {
            let dir = rename_fixture(hash, destinations)?;
            let root = dir.path();
            let oracle = git(root, &["diff", "-l2", "--name-status", "HEAD~", "HEAD"])?;
            let names = String::from_utf8(oracle.stdout)?;
            assert!(names.contains("R100\tbefore/exact\tafter/moved"));
            assert!(names.contains("before/same\tafter/same"));
            assert_eq!(
                names.contains("before/source\tafter/target"),
                destinations == 4
            );
            assert_eq!(oracle.stderr.is_empty(), destinations == 4);
            for cmd in ["diff", "log", "show"] {
                for options in [
                    &[][..],
                    &["-l2"],
                    &["-l0"],
                    &["-l", "1"],
                    &["-l-1"],
                    &["-l1", "-l3"],
                ] {
                    let mut args = vec!["-c", "diff.renameLimit=1", cmd, "--name-status"];
                    args.extend_from_slice(options);
                    match cmd {
                        "diff" => args.extend(["HEAD~", "HEAD"]),
                        "log" => args.extend(["--format=%s", "-n", "1"]),
                        _ => args.extend(["--format=%s", "HEAD"]),
                    }
                    compare(root, &args)?;
                }
            }
            git(root, &["config", "diff.renameLimit", "2"])?;
            for options in [
                &["diff", "--diff-algorithm=histogram", "HEAD~", "HEAD"][..],
                &["diff", "-M100%", "--name-status", "HEAD~", "HEAD"],
                &["diff", "--no-renames", "--name-status", "HEAD~", "HEAD"],
                &["diff", "-C", "-l1", "--name-status", "HEAD~", "HEAD"],
                &[
                    "-c",
                    "diff.renameLimit=0",
                    "diff",
                    "--name-status",
                    "HEAD~",
                    "HEAD",
                ],
                &[
                    "-c",
                    "diff.renameLimit=0",
                    "diff",
                    "-l1",
                    "--name-status",
                    "HEAD~",
                    "HEAD",
                ],
                &[
                    "-c",
                    "merge.renameLimit=0",
                    "diff",
                    "--name-status",
                    "HEAD~",
                    "HEAD",
                ],
                &["show", "-l1", "--format=%s", "HEAD"],
                &["show", "-l1", "--name-status", "--diff-filter=M", "HEAD"],
                &["show", "-l1", "-C", "--name-status", "HEAD"],
                &["log", "-l1", "--name-status", "--diff-filter=M", "-1"],
                &["log", "-l1", "--format=%s", "-p", "-n", "1"],
            ] {
                compare(root, options)?;
            }
        }
    }
    Ok(())
}

/// Read-only reproduction of the two upstream performance matrix commands.
/// The most recent merge may be tiny, so exercise a known oversize range too.
#[test]
#[ignore = "set RGIT_LINUX_REPO to a local Linux clone with v6.12 and v6.15"]
fn linux_history_and_histogram() -> Result {
    let path = std::env::var_os("RGIT_LINUX_REPO").ok_or("missing RGIT_LINUX_REPO")?;
    let root = Path::new(&path);
    for args in [
        &["log", "-E", "--grep=(fix|revert)", "-n", "100", "--oneline"][..],
        &["diff", "--diff-algorithm=histogram", "HEAD^1", "HEAD^2"],
        &["diff", "--diff-algorithm=histogram", "v6.12", "v6.15"],
    ] {
        let expected = git_command(root)
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("LC_ALL", "C")
            .args(args)
            .output()?;
        let actual = crate::support::rgit_subprocess(root, args)?;
        assert!(
            expected.status.success() && actual.status.success(),
            "{args:?}"
        );
        assert!(
            !expected.stdout.is_empty() && expected.stdout == actual.stdout,
            "{args:?}"
        );
        assert_eq!(expected.stderr, actual.stderr, "{args:?}");
    }
    Ok(())
}
