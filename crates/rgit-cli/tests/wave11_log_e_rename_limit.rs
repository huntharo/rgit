//! Black-box history pattern and exhaustive rename limit comparisons.
use crate::support::{Result, git, git_command, rgit};
use std::path::Path;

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
