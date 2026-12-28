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
