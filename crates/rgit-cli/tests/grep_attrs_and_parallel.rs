//! PWR-827. Black-box Git oracles for binary selection and ordered delivery.
use crate::support::{Result, git, rgit};
use rgit_core::grep::with_worktree_stats;
use std::{fs, path::Path};

fn compare(root: &Path, args: &[&str], oracle: &[&str]) -> Result {
    let expected = git(root, oracle)?;
    let actual = rgit(root, args)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?} {actual:?}"
    );
    assert_eq!(actual.stderr, expected.stderr, "{args:?}");
    assert!(
        actual.stdout == expected.stdout,
        "{args:?} first difference at byte {:?}, lengths {} vs {}",
        actual
            .stdout
            .iter()
            .zip(&expected.stdout)
            .position(|(a, b)| a != b),
        actual.stdout.len(),
        expected.stdout.len()
    );
    Ok(())
}

#[test]
fn diff_attributes_across_grep_sources() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "-b", "main", "--object-format", hash])?;
        fs::create_dir(root.join("nested"))?;
        fs::write(
            root.join(".gitattributes"),
            b"forced -diff\nmacro binary\ntext diff\nnested/* -diff\n",
        )?;
        fs::write(
            root.join("nested/.gitattributes"),
            b"reset* !diff\ntext diff\ninfo diff\n",
        )?;
        fs::write(
            root.join(".git/info/attributes"),
            b"nested/info -diff\nforced_info diff\n",
        )?;
        for path in [
            "forced",
            "macro",
            "plain",
            "nested/info",
            "nested/inherit",
            "nested/reset",
        ] {
            fs::write(root.join(path), b"needle one\nneedle two\n")?;
        }
        for path in [
            "text",
            "forced_info",
            "default_nul",
            "nested/reset_nul",
            "nested/text",
        ] {
            fs::write(root.join(path), b"needle\0one\nneedle two\n")?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "attributes"])?;
        let tree = git(root, &["rev-parse", "HEAD^{tree}"])?;
        let tree = std::str::from_utf8(&tree.stdout)?.trim();
        for source in ["", "--cached", "HEAD", tree] {
            for mode in ["", "-a", "--text", "-I", "-c"] {
                let mut args = vec!["grep", "-F"];
                if source == "--cached" {
                    args.push(source);
                }
                if !mode.is_empty() {
                    args.push(mode);
                }
                args.push("needle");
                if !source.starts_with("--") && !source.is_empty() {
                    args.push(source);
                }
                compare(root, &args, &args)?;
            }
        }
        // A worktree override wins even for cached and commit content. With
        // the file removed only worktree and cached walks fall back to the index.
        for missing in [false, true] {
            if missing {
                fs::remove_file(root.join(".gitattributes"))?;
            } else {
                fs::write(root.join(".gitattributes"), b"text -diff\nplain binary\n")?;
            }
            for args in [
                &["grep", "-F", "needle"][..],
                &["grep", "--cached", "-F", "needle"],
                &["grep", "-F", "needle", "HEAD"],
            ] {
                compare(root, args, args)?;
            }
        }
    }
    Ok(())
}

#[test]
fn binary_files_modes_follow_option_order() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main"])?;
    fs::write(root.join(".gitattributes"), b"one binary\n")?;
    for name in ["one", "two"] {
        fs::write(root.join(name), b"needle\n")?;
    }
    git(root, &["add", "."])?;
    for (flags, oracle) in [
        (["-a", "--binary-files=binary"], &["grep", "needle"][..]),
        (["-I", "--binary-files=text"], &["grep", "-a", "needle"]),
        (["--binary-files=text", "-I"], &["grep", "-I", "needle"]),
        (
            ["-a", "--binary-files=without-match"],
            &["grep", "-I", "needle"],
        ),
        (
            ["--binary-files=without-match", "--text"],
            &["grep", "-a", "needle"],
        ),
    ] {
        compare(root, &["grep", flags[0], flags[1], "needle"], oracle)?;
    }
    Ok(())
}

#[test]
fn parallel_high_match_order_matches_git() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-b", "main"])?;
    fs::write(root.join(".gitattributes"), b"*7 -diff\n*8 diff\n")?;
    for i in 0..160 {
        let line = if i % 10 == 8 { "hit\0\n" } else { "hit\n" };
        fs::write(root.join(format!("file{i:03}")), line.repeat(4096))?;
    }
    git(root, &["add", "."])?;
    let args = ["grep", "--threads=4", "-n", "-F", "hit"];
    let (result, stats) = with_worktree_stats(|| compare(root, &args, &args));
    result?;
    assert_eq!(stats.file_opens, 161);
    assert!(stats.worker_flushes > 0, "{stats:?}");
    assert_eq!(stats.worker_paths, stats.file_opens);
    Ok(())
}
