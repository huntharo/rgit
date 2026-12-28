//! Wave 8. Black-box comparisons for diff similarity and per-parent show.
use crate::support::{Result, fixture, git, git_command, rgit, same};
use std::{fs, path::PathBuf};

#[test]
fn similarity_percentages_match_git_at_span_and_rounding_boundaries() -> Result {
    let mut cases = vec![
        // Different lines share a bucket. 740 exact + 15 shared = 75.5%.
        (
            [
                b"012345678\n".repeat(74),
                b"left-xxxxxxxxxxx574\n".to_vec(),
                vec![b'A'; 240],
            ]
            .concat(),
            [
                b"012345678\n".repeat(74),
                b"right-yyyy3000\n".to_vec(),
                vec![0; 245],
            ]
            .concat(),
        ),
        (b"alpha\nbeta\n".repeat(40), b"alpha\r\nbeta\r\n".repeat(40)),
        (
            b"\0alpha\nbeta\n".repeat(40),
            b"\0alpha\r\nbeta\r\n".repeat(40),
        ),
        (b"one\ntwo\n".to_vec(), b"two\none\n".to_vec()),
        (vec![0xff; 4096], vec![0xff; 4096]),
    ];
    for len in [62, 63, 64, 65, 128, 191] {
        let line = |end: &[u8]| [&vec![b'x'; len][..], end, b"tail\n"].concat();
        cases.push((line(b"\n"), line(b"\r\n")));
        cases.push((line(b"a"), line(b"b")));
    }
    let rounding = cases.len();
    let common_bytes = [749, 750, 751, 990, 999];
    for common in common_bytes {
        let file = |fill| [vec![0; common - 1], vec![b'\n'], vec![fill; 1000 - common]].concat();
        // Full 64-byte runs of many nonzero bytes share a bucket.
        cases.push((file(0), file(2)));
    }
    for hash in ["sha1", "sha256"] {
        let dir = fixture(hash)?;
        let root = dir.path();
        git(root, &["config", "core.autocrlf", "false"])?;
        for (i, (before, _)) in cases.iter().enumerate() {
            fs::create_dir(root.join(i.to_string()))?;
            fs::write(root.join(format!("{i}/old")), before)?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "before"])?;
        for (i, (_, after)) in cases.iter().enumerate() {
            fs::remove_file(root.join(format!("{i}/old")))?;
            fs::write(root.join(format!("{i}/new")), after)?;
        }
        git(root, &["add", "-A"])?;
        git(root, &["commit", "-qm", "after"])?;
        for i in 0..cases.len() {
            let path = i.to_string();
            let args = ["diff", "--summary", "HEAD^", "HEAD", "--", &path];
            same(root, &args)?;
            if i >= rounding {
                let percent = common_bytes[i - rounding] / 10;
                assert!(
                    rgit(root, &args)?
                        .stdout
                        .ends_with(format!("({percent}%)\n").as_bytes())
                );
            }
        }
        for flag in ["-M75%", "-M76%", "-C", "-B", "-M100%"] {
            same(
                root,
                &["diff", flag, "--name-status", "HEAD^", "HEAD", "--", "0"],
            )?;
        }
    }
    Ok(())
}

#[test]
#[ignore = "set RGIT_LINUX_REPO to a local Linux clone with release tags"]
fn linux_release_summaries() -> Result {
    let root = PathBuf::from(std::env::var_os("RGIT_LINUX_REPO").ok_or("set RGIT_LINUX_REPO")?);
    eprintln!(
        "{}",
        String::from_utf8(git(&root, &["--version"])?.stdout)?.trim()
    );
    for n in [10, 11, 14, 17, 18] {
        let (a, b) = (format!("v6.{n}"), format!("v6.{}", n + 1));
        let args = ["diff", "--summary", &a, &b];
        let expected = git_command(&root)
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args(args)
            .output()?;
        let actual = rgit(&root, &args)?;
        assert!(
            expected.status.success() && actual.status.success(),
            "{args:?}"
        );
        assert!(!expected.stdout.is_empty());
        assert!(actual.stdout == expected.stdout, "{a}..{b} differs");
        eprintln!("{a}..{b} matched {} bytes", actual.stdout.len());
    }
    Ok(())
}

fn merges(hash: &str) -> Result<tempfile::TempDir> {
    use crate::w50_read_hotspot_audit::{import, init};
    let dir = init(hash)?;
    import(
        dir.path(),
        b"commit refs/heads/root
mark :1
committer Test <t@example.com> 1700000000 +0000
data 4
base
M 100644 inline same
data 5
base

M 100644 inline untouched
data 2
u

commit refs/heads/left
mark :2
committer Test <t@example.com> 1700000001 +0000
data 4
left
from :1
M 100644 inline one/left
data 2
l

M 100644 inline same
data 5
left

commit refs/heads/right
mark :3
committer Test <t@example.com> 1700000002 +0000
data 5
right
from :1
M 100644 inline two/right
data 2
r

M 100644 inline same
data 6
right

commit refs/heads/main
mark :4
committer Test <t@example.com> 1700000003 +0000
data 5
merge
from :2
merge :3
M 100644 inline two/right
data 2
r

M 100644 inline same
data 6
merge

commit refs/heads/octopus
mark :5
committer Test <t@example.com> 1700000004 +0000
data 4
octo
from :2
merge :3
merge :1
M 100644 inline two/right
data 2
r

M 100644 inline same
data 6
merge

commit refs/heads/single
mark :6
committer Test <t@example.com> 1700000005 +0000
data 6
single
from :4
merge :2

commit refs/heads/empty
mark :7
committer Test <t@example.com> 1700000006 +0000
data 5
empty
from :4
merge :5

",
    )?;
    Ok(dir)
}

#[test]
fn separate_merge_headers_paths_and_output_modes() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = merges(hash)?;
        let root = dir.path();
        for options in [
            "",
            "-p",
            "--stat",
            "--stat -p",
            "--raw",
            "--raw -p",
            "--numstat",
            "--shortstat",
            "--name-only",
            "--name-status",
            "--summary",
            "--compact-summary",
            "--dirstat",
            "--dirstat=lines,0",
            "--dirstat-by-file",
            "-s",
            "--no-patch",
            "--raw --stat --summary -p",
        ] {
            let args: Vec<_> = ["show", "-m"]
                .into_iter()
                .chain(options.split_whitespace())
                .collect();
            same(root, &args)?;
            same(root, &[&args[..], &["--format=%H"]].concat())?;
        }
        for options in [
            "--oneline --abbrev=10 --stat",
            "--format=%h:%P:%s --name-status",
            "--format= --name-only",
            "--format= --stat",
            "--format=format:%h -p",
            "--format=format:%h --name-only main left root",
            "--no-commit-id --raw",
            "--no-commit-id --name-only",
            "--raw --name-only",
            "--stat --numstat --shortstat --summary",
            "--format=format:%s --stat",
            "--format=raw --name-only",
            "--format=fuller -s",
            "--stat -- one",
            "--name-only -- two",
            "--name-status -- same",
            "--stat -- untouched",
            "-s -- one",
            "--diff-filter=A --name-status",
            "--diff-filter=D --name-only",
            "--summary -- same",
            "--stat --format=%H octopus",
            "--oneline --name-status octopus",
            "octopus",
            "single",
            "empty",
            "left",
            "root",
            "--stat main left root",
            "--name-status --oneline root main octopus",
            "--format=%H --stat octopus main main",
            "--name-only main left root -- one",
        ] {
            let args: Vec<_> = ["show", "-m"]
                .into_iter()
                .chain(options.split_whitespace())
                .collect();
            same(root, &args)?;
        }
    }
    Ok(())
}

#[test]
fn last_merge_option_wins_and_first_parent_keeps_pretty_parents() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = merges(hash)?;
        for options in [
            "-m -m",
            "-m --first-parent",
            "--first-parent -m",
            "-m --first-parent -- one",
            "-m -c",
            "-c -m",
            "--cc -m",
            "-m --cc",
            "-m --cc --first-parent",
            "-m --cc -- one",
            "-m -c -- two",
            "-m --cc -- untouched",
            "-m --cc --first-parent -- one",
            "-m --cc --summary",
            "-m --cc --compact-summary",
            "-m --cc --dirstat",
            "-m --remerge-diff -- one",
            "-m --remerge-diff --raw",
            "-m --remerge-diff",
            "--remerge-diff -m",
            "-m -p -s",
            "-m -s -p",
            "-m --stat -s",
            "-m --name-status -s",
            "-m -s --name-only",
            "-m -s --stat",
        ] {
            let args: Vec<_> = ["show"]
                .into_iter()
                .chain(options.split_whitespace())
                .collect();
            same(dir.path(), &args)?;
            same(
                dir.path(),
                &[&["show", "--format=%H:%P", "--stat"], &args[1..]].concat(),
            )?;
        }
    }
    Ok(())
}
