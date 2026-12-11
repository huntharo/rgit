//! Independent Git histories and filesystem pairs for porcelain output.
#![allow(dead_code)]

use crate::support;

use std::{
    fs,
    path::{Path, PathBuf},
};
use support::{Result, git, git_command, rgit};

fn fixture(hash: &str, refs: &str) -> Result<(tempfile::TempDir, PathBuf)> {
    let temp = tempfile::tempdir()?;
    let root = dunce::canonicalize(temp.path())?;
    git(
        &root,
        &[
            "init",
            "-q",
            "-b",
            "main",
            "--object-format",
            hash,
            "--ref-format",
            refs,
        ],
    )?;
    git(&root, &["config", "core.autocrlf", "false"])?;
    Ok((temp, root))
}

fn commit(root: &Path, subject: &str, time: u64) -> Result {
    let output = git_command(root)
        .env("GIT_AUTHOR_DATE", format!("{time} -0730"))
        .env("GIT_COMMITTER_DATE", format!("{} +0545", time + 1))
        .args([
            "commit",
            "--no-gpg-sign",
            "-qm",
            subject,
            "-m",
            "A body.\nAnother line.",
        ])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn same(root: &Path, args: &[&str]) -> Result {
    let expected = git_command(root).args(args).output()?;
    let actual = rgit(root, args)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{args:?}\nrgit: {}\ngit: {}",
        String::from_utf8_lossy(&actual.stderr),
        String::from_utf8_lossy(&expected.stderr)
    );
    assert!(
        actual.stdout == expected.stdout,
        "{args:?}\nrgit: {:?}\ngit: {:?}",
        String::from_utf8_lossy(&actual.stdout),
        String::from_utf8_lossy(&expected.stdout)
    );
    Ok(())
}

#[test]
fn pretty_dates_graph_and_object_output_match_git_across_layouts() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let (_tmp, root) = fixture(hash, refs)?;
            fs::create_dir_all(root.join("dir/sub"))?;
            fs::write(root.join("dir/binary"), b"raw\0\xff\n")?;
            fs::write(root.join("dir/sub/file"), b"first\n")?;
            git(&root, &["add", "."])?;
            commit(&root, "First .! subject", 1_700_000_000)?;
            git(&root, &["tag", "-a", "base", "-m", "Base"])?;
            git(&root, &["branch", "topic"])?;
            fs::write(root.join("dir/sub/file"), b"second\n")?;
            git(&root, &["add", "."])?;
            commit(&root, "Second", 1_700_000_100)?;
            git(&root, &["switch", "-q", "topic"])?;
            fs::write(root.join("topic"), b"topic\n")?;
            git(&root, &["add", "."])?;
            commit(&root, "Topic", 1_700_000_200)?;
            git(&root, &["switch", "-q", "main"])?;
            git(&root, &["merge", "--no-edit", "--no-gpg-sign", "topic"])?;

            for preset in [
                "oneline",
                "short",
                "medium",
                "full",
                "fuller",
                "raw",
                "reference",
            ] {
                let format = format!("--pretty={preset}");
                same(&root, &["log", &format, "--abbrev=10", "-n2"])?;
                same(&root, &["show", "-s", &format, "HEAD^1"])?;
            }
            for mode in [
                "default",
                "iso",
                "iso-strict",
                "short",
                "unix",
                "raw",
                "rfc2822",
                "format:%Y/%m/%d %H:%M:%S %z (%a)",
            ] {
                let date = format!("--date={mode}");
                same(&root, &["log", &date, "--pretty=fuller", "-n1", "base"])?;
                same(
                    &root,
                    &["show", "-s", &date, "--format=%ad%n%cd", "base^{}"],
                )?;
            }
            same(
                &root,
                &[
                    "log",
                    "--abbrev=11",
                    "--format=%H%x00%h|%T|%t|%P|%p|%an|%ae|%aI|%at|%cn|%ce|%cI|%ct|%s|%f|%b|%B|%d|%D|%S|%%",
                    "HEAD^1",
                ],
            )?;
            same(&root, &["log", "--format=format:%H%n%s", "-n2"])?;
            same(&root, &["log", "--oneline", "--no-abbrev-commit", "-n2"])?;
            same(
                &root,
                &[
                    "log",
                    "--format=%C(auto,red)%s%C(reset)",
                    "--color=never",
                    "-n1",
                ],
            )?;
            same(
                &root,
                &[
                    "log",
                    "--color=always",
                    "--format=%C(auto,red)%s%C(reset)",
                    "-n1",
                ],
            )?;
            same(&root, &["log", "--graph", "--oneline", "--decorate", "-n3"])?;
            same(&root, &["log", "--graph", "--oneline", "base..main"])?;
            let symmetric = ["log", "--graph", "--format=%h%n%s", "main^1...main^2"];
            let normalize = |output: Vec<u8>| {
                output
                    .split(|&b| b == b'\n')
                    .map(|line| line.trim_ascii_start().to_vec())
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                normalize(rgit(&root, &symmetric)?.stdout),
                normalize(git(&root, &symmetric)?.stdout)
            );
            for rev in ["HEAD:dir/binary", "HEAD:dir", "HEAD:"] {
                same(&root, &["show", rev])?;
            }
            for mode in [
                "--stat",
                "--numstat",
                "--shortstat",
                "--name-only",
                "--name-status",
                "--no-patch",
            ] {
                same(&root, &["show", mode, "--format=%s", "HEAD^1"])?;
            }
        }
    }
    Ok(())
}

#[test]
fn octopus_graph_matches_tip_and_retains_all_parent_lanes() -> Result {
    let (_tmp, root) = fixture("sha1", "files")?;
    fs::write(root.join("root"), b"root\n")?;
    git(&root, &["add", "."])?;
    commit(&root, "root", 1_700_000_000)?;
    for branch in ["one", "two", "three"] {
        git(&root, &["branch", branch])?;
    }
    for (index, branch) in ["main", "one", "two", "three"].into_iter().enumerate() {
        git(&root, &["switch", "-q", branch])?;
        fs::write(root.join(branch), b"new\n")?;
        git(&root, &["add", "."])?;
        commit(&root, branch, 1_700_000_010 + index as u64)?;
    }
    git(&root, &["switch", "-q", "main"])?;
    git(
        &root,
        &["merge", "--no-edit", "--no-gpg-sign", "one", "two", "three"],
    )?;
    same(&root, &["log", "--graph", "--oneline", "-n2"])?;
    let args = ["log", "--graph", "--format=%H"];
    let extract = |output: Vec<u8>| {
        output
            .split(|&b| b == b'\n')
            .filter(|line| line.contains(&b'*'))
            .filter_map(|line| line.rsplit(|&b| b == b' ').next().map(<[u8]>::to_vec))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        extract(rgit(&root, &args)?.stdout),
        extract(git(&root, &args)?.stdout)
    );
    Ok(())
}

#[test]
fn diff_output_and_content_options_match_git_across_layouts() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let (_tmp, root) = fixture(hash, refs)?;
            fs::write(root.join("a"), b"heading\nline one\nline two\nline three\n")?;
            fs::write(root.join("b"), b"raw\0\xff\n")?;
            fs::write(root.join("gone"), b"gone\n")?;
            git(&root, &["add", "."])?;
            commit(&root, "before", 1_700_000_000)?;

            fs::write(root.join("a"), b"heading\nline one\nline two\nline four\n")?;
            fs::write(root.join("b"), b"changed\0\xff\n")?;
            fs::remove_file(root.join("gone"))?;
            for mode in [
                "--numstat",
                "--shortstat",
                "--raw",
                "--name-only",
                "--name-status",
            ] {
                same(&root, &["diff", mode])?;
                same(&root, &["diff", mode, "-z"])?;
            }
            same(&root, &["diff", "-U0", "--", "a"])?;
            same(&root, &["diff", "--unified=1", "--", "a"])?;
            same(&root, &["diff", "--name-status", "--diff-filter=d"])?;
            same(&root, &["diff", "--name-status", "--diff-filter=D*"])?;
            same(&root, &["diff", "--name-status", "--diff-filter=A*"])?;
            git(&root, &["add", "-A"])?;
            for mode in [
                "--numstat",
                "--shortstat",
                "--raw",
                "--name-only",
                "--name-status",
            ] {
                same(&root, &["diff", "--staged", mode])?;
            }
            commit(&root, "after", 1_700_000_100)?;
            for mode in [
                "--numstat",
                "--shortstat",
                "--raw",
                "--name-only",
                "--name-status",
            ] {
                same(&root, &["diff", mode, "HEAD^", "HEAD"])?;
            }
            fs::write(
                root.join("a"),
                b"heading\nline   one \n\nline two\nline four\n",
            )?;
            same(&root, &["diff", "-w", "--numstat"])?;
            same(
                &root,
                &["diff", "-b", "--ignore-blank-lines", "--exit-code"],
            )?;
            fs::write(
                root.join("a"),
                b"heading\n \tline one \n<<<<<<< HEAD\n======= \n>>>>>>> other\n",
            )?;
            same(&root, &["diff", "--check"])?;
            same(&root, &["diff", "--check", "--exit-code"])?;
            git(&root, &["add", "a"])?;
            same(&root, &["diff", "--cached", "--check"])?;
        }
    }
    Ok(())
}

#[test]
fn standalone_diff_matches_git_outside_a_repository() -> Result {
    let temp = tempfile::tempdir()?;
    let root = dunce::canonicalize(temp.path())?;
    fs::create_dir_all(root.join("left/sub"))?;
    fs::create_dir_all(root.join("right/sub"))?;
    fs::write(root.join("left/sub/file"), b"raw\0\x80\n")?;
    fs::write(root.join("right/sub/file"), b"changed\0\xff\n")?;
    fs::write(root.join("left/deleted"), b"deleted\n")?;
    fs::write(root.join("right/added"), b"added\n")?;
    for mode in [
        "--raw",
        "--name-only",
        "--name-status",
        "--numstat",
        "--shortstat",
        "--stat",
    ] {
        same(&root, &["diff", "--no-index", mode, "--", "left", "right"])?;
    }
    same(
        &root,
        &["diff", "--no-index", "--numstat", "-z", "left", "right"],
    )?;
    same(&root, &["diff", "--no-index", "left", "left"])?;
    same(
        &root,
        &["diff", "--no-index", "left/sub/file", "right/sub/file"],
    )?;
    same(&root, &["diff", "--no-index", "left/sub/file", "right/sub"])?;
    fs::write(root.join("old"), b"a\nb\nc\nd\n")?;
    fs::write(root.join("new"), b"a\nB \nc\nd\n")?;
    same(&root, &["diff", "--no-index", "-U0", "old", "new"])?;
    same(&root, &["diff", "--no-index", "--check", "old", "new"])?;
    same(&root, &["diff", "--no-index", "--quiet", "old", "new"])?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn standalone_diff_preserves_non_utf8_paths_and_patch_bytes() -> Result {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt, process::Command};
    let temp = tempfile::tempdir()?;
    let root = dunce::canonicalize(temp.path())?;
    let left = OsStr::from_bytes(b"left-\x80");
    let right = OsStr::from_bytes(b"right-\xff");
    let left = match fs::write(root.join(left), b"left \x80\n") {
        Ok(()) => left,
        Err(error) if cfg!(target_os = "macos") && error.raw_os_error() == Some(92) => {
            eprintln!(
                "SKIP: APFS refuses non-UTF-8 pathnames. Testing raw patch bytes with UTF-8 names."
            );
            let fallback = OsStr::new("left");
            fs::write(root.join(fallback), b"left \x80\n")?;
            fallback
        }
        Err(error) => return Err(error.into()),
    };
    let right = if left == OsStr::new("left") {
        OsStr::new("right")
    } else {
        right
    };
    fs::write(root.join(right), b"right \xff\n")?;
    for opts in [&["-U0"][..], &["--numstat", "-z"]] {
        let expected = git_command(&root)
            .args(["diff", "--no-index"])
            .args(opts)
            .args([left, right])
            .output()?;
        let actual = Command::new(env!("CARGO_BIN_EXE_rgit"))
            .arg("-C")
            .arg(&root)
            .args(["diff", "--no-index"])
            .args(opts)
            .args([left, right])
            .output()?;
        assert_eq!(actual.status.code(), Some(1));
        assert_eq!(actual.stdout, expected.stdout);
    }
    Ok(())
}

#[test]
fn blank_line_filter_preserves_raw_and_name_rows() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let (_tmp, root) = fixture(hash, refs)?;
            fs::write(root.join("tracked"), b"content\n")?;
            git(&root, &["add", "tracked"])?;
            commit(&root, "base", 1_700_000_000)?;
            fs::write(root.join("tracked"), b"content\n\n")?;
            for mode in ["--raw", "--name-only", "--name-status"] {
                same(&root, &["diff", "--ignore-blank-lines", mode, "-z"])?;
            }
            same(&root, &["diff", "--ignore-blank-lines", "--exit-code"])?;
        }
    }
    Ok(())
}

#[test]
fn diff_combines_stat_and_shortstat() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let (_tmp, root) = fixture(hash, refs)?;
            fs::write(root.join("tracked"), b"before\n")?;
            git(&root, &["add", "tracked"])?;
            commit(&root, "base", 1_700_000_000)?;
            fs::write(root.join("tracked"), b"after\n")?;
            same(&root, &["diff", "--stat", "--shortstat"])?;
        }
    }
    Ok(())
}

#[test]
fn graph_rows_preserve_criss_cross_commits_across_shallow_boundaries() -> Result {
    use std::collections::{BTreeMap, BTreeSet};

    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let (_tmp, root) = fixture(hash, refs)?;
            fs::write(root.join("file"), b"base\n")?;
            git(&root, &["add", "file"])?;
            commit(&root, "root", 1_700_000_000)?;
            let id = |args: &[&str]| -> Result<String> {
                Ok(String::from_utf8(git(&root, args)?.stdout)?
                    .trim()
                    .to_owned())
            };
            let base = id(&["rev-parse", "HEAD"])?;
            let tree = id(&["rev-parse", "HEAD^{tree}"])?;
            let make = |subject: &str, parents: &[&str]| -> Result<String> {
                let mut args = vec!["commit-tree", tree.as_str(), "-m", subject];
                for &parent in parents {
                    args.extend(["-p", parent]);
                }
                id(&args)
            };
            let left = make("left", &[&base])?;
            let right = make("right", &[&base])?;
            let left_merge = make("left merge", &[&left, &right])?;
            let right_merge = make("right merge", &[&right, &left])?;
            let tip = make("tip", &[&left_merge, &right_merge])?;

            for shallow in [false, true] {
                if shallow {
                    fs::write(root.join(".git/shallow"), format!("{left}\n{right}\n"))?;
                }
                let args = ["log", "--graph", "--format=%H", tip.as_str()];
                let rows = |bytes: &[u8]| -> Vec<Vec<u8>> {
                    bytes
                        .split(|&byte| byte == b'\n')
                        .filter(|line| line.contains(&b'*'))
                        .filter_map(|line| line.rsplit(|&byte| byte == b' ').next())
                        .map(<[u8]>::to_vec)
                        .collect()
                };
                let expected = rows(&git(&root, &args)?.stdout);
                let actual = rgit(&root, &args)?;
                assert!(actual.status.success(), "{actual:?}");
                let actual = rows(&actual.stdout);
                let unique = actual.iter().collect::<BTreeSet<_>>();
                assert_eq!(unique.len(), actual.len());
                assert_eq!(unique, expected.iter().collect());
                let position: BTreeMap<_, _> = actual
                    .iter()
                    .enumerate()
                    .map(|(i, oid)| (oid.as_slice(), i))
                    .collect();
                for (child, parent) in [
                    (&tip, &left_merge),
                    (&tip, &right_merge),
                    (&left_merge, &left),
                    (&left_merge, &right),
                    (&right_merge, &left),
                    (&right_merge, &right),
                ] {
                    assert!(position[child.as_bytes()] < position[parent.as_bytes()]);
                }
                assert_eq!(position.contains_key(base.as_bytes()), !shallow);
            }
        }
    }
    Ok(())
}

#[test]
fn source_placeholder_prefers_named_refs_and_retains_detached_head() -> Result {
    for hash in ["sha1", "sha256"] {
        for refs in ["files", "reftable"] {
            let (_tmp, root) = fixture(hash, refs)?;
            fs::write(root.join("tracked"), b"base\n")?;
            git(&root, &["add", "tracked"])?;
            commit(&root, "base", 1_700_000_000)?;
            git(&root, &["branch", "side"])?;
            fs::write(root.join("tracked"), b"main\n")?;
            git(&root, &["add", "tracked"])?;
            commit(&root, "main", 1_700_000_100)?;
            same(&root, &["log", "--all", "--format=%H%x00%S"])?;

            git(&root, &["switch", "-q", "--detach"])?;
            fs::write(root.join("detached"), b"detached\n")?;
            git(&root, &["add", "detached"])?;
            commit(&root, "detached", 1_700_000_200)?;
            same(&root, &["log", "--all", "--format=%H%x00%S"])?;
        }
    }
    Ok(())
}
