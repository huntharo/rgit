//! Black-box history comparisons for PWR-1017 and PWR-1018.
use crate::support::{Result, git, git_command, rgit, rgit_subprocess};
use std::{fs, path::Path};

fn compare(root: &Path, args: &[&str]) -> Result {
    let expected = git(root, args)?;
    let got = rgit(root, args)?;
    assert_eq!(
        got.status.code(),
        expected.status.code(),
        "{args:?}: {}",
        String::from_utf8_lossy(&got.stderr)
    );
    assert_eq!(
        got.stdout,
        expected.stdout,
        "{args:?}: {:?} vs {:?}",
        String::from_utf8_lossy(&got.stdout),
        String::from_utf8_lossy(&expected.stdout)
    );
    assert_eq!(got.stderr, expected.stderr, "{args:?}");
    Ok(())
}

fn commit(root: &Path, message: &str, author: &str, committer: &str) -> Result {
    git(root, &["add", "-A"])?;
    let out = git_command(root)
        .env("GIT_AUTHOR_DATE", author)
        .env("GIT_COMMITTER_DATE", committer)
        .args(["commit", "-qm", message])
        .output()?;
    assert!(out.status.success(), "{out:?}");
    Ok(())
}

#[test]
fn trailer_blocks_short_local_dates_and_directory_damage() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    fs::create_dir_all(root.join("a/nested"))?;
    fs::write(root.join("a/first"), b"short\n")?;
    fs::write(root.join("a/nested/n"), b"longer\nline here\n")?;
    fs::write(root.join("other"), b"one\ntwo\n")?;
    commit(
        root,
        "root without trailers",
        "1704067200 -0800",
        "1704067200 +0630",
    )?;
    fs::write(root.join("a/nested/n"), b"new\n")?;
    fs::create_dir(root.join("b"))?;
    fs::write(root.join("b/more"), b"new file\n")?;
    commit(
        root,
        "subject\n\nNot-a-trailer: body\n\nReviewed-by: Alice\n  continuation\nSigned-off-by: Test <test@example.invalid>\nReviewed-by: Bob",
        "1704067200 -0800",
        "1704067200 +0630",
    )?;
    for format in [
        "%as|%cs",
        "%(trailers)",
        "%(trailers:only)",
        "%(trailers:only,unfold)",
        "%(trailers:valueonly)",
        "%(trailers:key=REVIEWED-by)",
        "%(trailers:separator=%x2C%x20)",
        "%(trailers:separator=%n%%)",
        "%(trailers:key=Reviewed-by,valueonly,unfold,separator=%x7C)",
        "%(trailers:keyonly,separator=%x00)",
        "%(trailers:key=Reviewed-by,key=Signed-off-by,key_value_separator=%x3D,separator=%x7c)",
        "%(trailers:key=Absent)",
        "%(trailers:unknown)",
    ] {
        compare(root, &["log", &format!("--format=<{format}>"), "HEAD"])?;
    }
    compare(root, &["log", "--stat", "--dirstat=files,0", "-1"])?;
    compare(root, &["log", "--oneline", "--dirstat=lines,0", "-1"])?;
    for option in ["--name-only", "--name-status", "--patch"] {
        compare(root, &["log", "--dirstat", option, "-1"])?;
    }
    compare(root, &["log", "--no-patch", "--dirstat", "-1"])?;
    compare(root, &["log", "--dirstat", "--no-patch", "-1"])?;
    for arg in [
        "--dirstat",
        "--dirstat=files,0",
        "--dirstat=lines,cumulative,5",
        "--dirstat=changes,noncumulative,10.5",
    ] {
        compare(root, &["log", arg, "HEAD"])?;
        compare(root, &["log", "--format=%s", arg, "HEAD", "--", "a"])?;
    }
    Ok(())
}

#[test]
fn names_and_order_on_skewed_packed_history_and_bare_follow() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &["init", "-qb", "main", &format!("--object-format={hash}")],
        )?;
        fs::write(root.join("old"), b"some\nfile\n")?;
        commit(root, "base", "1704067200 +0000", "1704067200 +0000")?;
        git(root, &["checkout", "-qb", "side"])?;
        fs::write(root.join("other"), b"side\n")?;
        commit(root, "side", "1704067202 +0000", "1704067201 +0000")?;
        git(root, &["checkout", "-q", "main"])?;
        fs::rename(root.join("old"), root.join("new"))?;
        commit(root, "rename", "1704067201 +0000", "1704067202 +0000")?;
        git(root, &["merge", "-q", "--no-ff", "-m", "merge", "side"])?;
        git(root, &["tag", "-a", "-m", "release", "v1"])?;
        for packed in [false, true] {
            if packed {
                git(root, &["repack", "-adq"])?;
                git(
                    root,
                    &["commit-graph", "write", "--reachable", "--changed-paths"],
                )?;
            }
            compare(
                root,
                &["rev-list", "--author-date-order", "--max-count=3", "main"],
            )?;
            compare(
                root,
                &["log", "--simplify-merges", "-n", "3", "--format=%H", "main"],
            )?;
            compare(
                root,
                &[
                    "rev-list",
                    "--author-date-order",
                    "--parents",
                    "--skip=1",
                    "--reverse",
                    "-n",
                    "2",
                    "main~2..main",
                ],
            )?;
            compare(root, &["name-rev", "main", "main^2", "main~2"])?;
            compare(root, &["name-rev", "--name-only", "v1"])?;
            compare(root, &["describe", "--contains", "main^2", "main~2"])?;
        }
        let bare = tempfile::tempdir()?;
        git(
            root,
            &[
                "clone",
                "-q",
                "--bare",
                ".",
                bare.path().to_str().ok_or("path")?,
            ],
        )?;
        compare(
            bare.path(),
            &[
                "log",
                "--follow",
                "-n",
                "10",
                "--format=%H",
                "main",
                "--",
                "new",
            ],
        )?;
    }
    Ok(())
}

#[test]
fn unknown_option_status_matches_git_and_help_is_successful() -> Result {
    let dir = tempfile::tempdir()?;
    git(dir.path(), &["init", "-qb", "main"])?;
    for (cmd, code) in [("diff", 129), ("grep", 129), ("show", 128), ("log", 128)] {
        let expected = git_command(dir.path())
            .args([cmd, "--not-a-real-opt"])
            .output()?;
        assert_eq!(expected.status.code(), Some(code), "{cmd}");
        let bad = rgit_subprocess(dir.path(), &[cmd, "--not-a-real-opt"])?;
        assert_eq!(bad.status.code(), expected.status.code(), "{cmd}: {bad:?}");
        assert!(!bad.stderr.is_empty());
        assert!(
            rgit_subprocess(dir.path(), &[cmd, "--help"])?
                .status
                .success()
        );
    }
    assert!(
        rgit_subprocess(dir.path(), &["--version"])?
            .status
            .success()
    );
    Ok(())
}

#[test]
fn direct_merge_parent_and_its_ancestors_keep_the_same_name() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    fs::write(root.join("source"), b"a\n")?;
    commit(root, "root", "1700000000 +0000", "1700000000 +0000")?;
    let tree = String::from_utf8(git(root, &["rev-parse", "HEAD^{tree}"])?.stdout)?;
    let mut serial = 0;
    let mut node = |parents: &[&str]| -> Result<String> {
        let mut cmd = git_command(root);
        serial += 1;
        cmd.args(["commit-tree", tree.trim(), "-m", &format!("c{serial}")]);
        for parent in parents {
            cmd.args(["-p", parent]);
        }
        let out = cmd.output()?;
        assert!(out.status.success(), "{out:?}");
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    };
    let shared = node(&["HEAD"])?;
    let separate = node(&[])?;
    let mut left = node(&[&separate, &shared])?;
    for _ in 0..6 {
        left = node(&[&left])?;
    }
    let mut right = shared.clone();
    for _ in 0..3 {
        right = node(&[&right])?;
    }
    let tip = node(&[&left, &right])?;
    git(root, &["update-ref", "refs/heads/main", &tip])?;
    git(root, &["tag", "-am", "marker", "marker", &tip])?;
    git(root, &["commit-graph", "write", "--reachable"])?;
    // main^2~3 is shorter in hops, but main~7^2 names the merge's
    // second parent directly. It carries that name back to its parent.
    compare(
        root,
        &["name-rev", "--refs=refs/heads/main", "main^2~3", "main^2~4"],
    )?;
    compare(root, &["describe", "--contains", "main^2~3", "main^2~4"])?;
    Ok(())
}

#[test]
fn cherry_pick_marker_and_ordered_trailer_filters() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-qb", "main"])?;
    for message in [
        "subject\n\n(cherry picked from commit abc)",
        "subject\n\nOther: foo\n(cherry picked from commit abc)",
        "subject\n\nSigned-off-by: Alice\nfree text\nOther: Bob",
    ] {
        git(root, &["commit", "--allow-empty", "-qm", message])?;
        for opts in [
            "",
            ":only",
            ":key=Other,only=false",
            ":only=false,key=Other",
            ":key=Other,only=false,separator=|",
        ] {
            let fmt = format!("--format=<%(trailers{opts})>");
            compare(root, &["log", "-1", &fmt])?;
            compare(root, &["for-each-ref", &fmt, "refs/heads/main"])?;
        }
    }
    Ok(())
}

#[test]
fn bounded_author_walk_excludes_packed_and_kept_commits() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    git(root, &["commit", "--allow-empty", "-qm", "tip"])?;
    git(root, &["repack", "-adq"])?;
    git(root, &["commit-graph", "write", "--reachable"])?;
    for file in fs::read_dir(root.join(".git/objects/pack"))? {
        let path = file?.path();
        if path.extension().is_some_and(|ext| ext == "pack") {
            fs::write(path.with_extension("keep"), "retained\n")?;
        }
    }
    for flag in ["--unpacked", "--no-kept-objects"] {
        let args = ["rev-list", flag, "--author-date-order", "-n", "1", "HEAD"];
        assert!(git(root, &args)?.stdout.is_empty());
        compare(root, &args)?;
    }
    Ok(())
}

#[test]
fn dirstat_uses_pickaxe_and_follow_pairs() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"])?;
    for folder in ["a", "b"] {
        fs::create_dir(root.join(folder))?;
        fs::write(root.join(folder).join("f"), format!("base {folder}\n"))?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    fs::write(root.join("a/f"), "base a\nword\n")?;
    fs::write(root.join("b/f"), "independent\n")?;
    git(root, &["commit", "-qam", "change"])?;
    for mode in [
        "--dirstat=files,0",
        "--dirstat=changes,0",
        "--dirstat=lines,0",
    ] {
        compare(root, &["log", "-1", "-Sword", mode])?;
        compare(root, &["log", "-1", "-Gword", mode, "-p"])?;
        compare(
            root,
            &["log", "-1", "-Sword", "--pickaxe-all", mode, "--stat"],
        )?;
    }
    git(root, &["mv", "a/f", "b/renamed"])?;
    git(root, &["commit", "-qm", "move"])?;
    for mode in [
        "--dirstat=files,0",
        "--dirstat=changes,0",
        "--dirstat=lines,0",
    ] {
        compare(root, &["log", "--follow", mode, "--", "b/renamed"])?;
    }
    Ok(())
}
