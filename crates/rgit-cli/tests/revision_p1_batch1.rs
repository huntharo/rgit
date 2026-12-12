//! Independent fixtures for the PWR-660 catalog. Git supplies the expected bytes.
use crate::support::{Result, fixture, git, git_command, rgit, same};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};
use tempfile::tempdir;

fn oid(root: &Path, name: &str) -> Result<String> {
    Ok(String::from_utf8(git(root, &["rev-parse", name])?.stdout)?
        .trim()
        .into())
}

fn commit(root: &Path, file: &str, message: &str, authored: u32, committed: u32) -> Result {
    fs::write(root.join(file), format!("{message}\n"))?;
    git(root, &["add", file])?;
    let out = git_command(root)
        .args(["commit", "-m", message])
        .env(
            "GIT_AUTHOR_DATE",
            format!("@{} +0000", 1767225600 + authored),
        )
        .env(
            "GIT_COMMITTER_DATE",
            format!("@{} +0000", 1767225600 + committed),
        )
        .output()?;
    assert!(out.status.success(), "{out:?}");
    Ok(())
}

// upstream=t0100
// upstream=t1507
// upstream=t1508
#[test]
fn checkout_and_tracking_selectors() -> Result {
    for (hash, refs) in [("sha1", "files"), ("sha256", "reftable")] {
        let repo = tempdir()?;
        let p = repo.path();
        git(
            p,
            &[
                "init",
                "-b",
                "main",
                "--object-format",
                hash,
                "--ref-format",
                refs,
            ],
        )?;
        commit(p, "base", "first", 0, 0)?;
        git(p, &["checkout", "-b", "other"])?;
        commit(p, "topic", "side", 20, 20)?;
        git(p, &["checkout", "main"])?;
        commit(p, "tracked", "later", 40, 40)?;
        git(p, &["remote", "add", "origin", "."])?;
        for branch in ["main", "other"] {
            git(
                p,
                &[
                    "update-ref",
                    &format!("refs/remotes/origin/{branch}"),
                    branch,
                ],
            )?;
            git(
                p,
                &[
                    "branch",
                    "--set-upstream-to",
                    &format!("origin/{branch}"),
                    branch,
                ],
            )?;
        }
        if hash == "sha256" {
            git(p, &["repack", "-ad"])?;
        }
        for name in [
            "@{-1}",
            "@{-2}",
            "@{-1}^",
            "@{u}",
            "other@{upstream}",
            "@{-1}@{u}",
            "@{push}",
            "@{0}",
            "@{1}",
            "HEAD@{2}",
            "other@{1}",
            "main@{2026-01-01T00:00:30Z}",
            "@{u}^",
        ] {
            same(p, &["rev-parse", "--verify", name])?;
        }
        for flag in ["--symbolic-full-name", "--abbrev-ref"] {
            same(
                p,
                &["rev-parse", flag, "@{-1}", "@{u}", "other@{push}", "@{1}"],
            )?;
        }
        same(p, &["rev-list", "--count", "@{-1}...@{u}"])?;
        same(p, &["rev-parse", "-"])?;
        same(p, &["rev-parse", "--verify", "-"])?;
        same(p, &["rev-parse", "--verify", "--quiet", "@{-99}"])?;
    }
    Ok(())
}

// upstream=t1500
// upstream=t1510
// upstream=t1513
#[test]
fn directory_queries_and_path_prefixes() -> Result {
    let repo = fixture("sha1")?;
    let p = repo.path();
    let nested = p.join("one/two");
    fs::create_dir_all(&nested)?;
    let bare = tempdir()?;
    git(bare.path(), &["init", "--bare"])?;
    for path in [p, nested.as_path(), bare.path()] {
        same(
            path,
            &[
                "rev-parse",
                "--git-dir",
                "--git-common-dir",
                "--is-inside-work-tree",
                "--is-inside-git-dir",
                "--is-bare-repository",
                "--show-prefix",
            ],
        )?;
        same(path, &["rev-parse", "--show-toplevel"])?;
    }
    same(
        p,
        &[
            "rev-parse",
            "--prefix",
            "one/two/",
            "--show-prefix",
            "HEAD",
            "--",
            "file",
            "../sibling",
            "a b",
        ],
    )?;
    same(p, &["rev-parse", "--short=100", "HEAD"])?;
    same(p, &["rev-parse", "--short=2", "HEAD"])?;
    Ok(())
}

// upstream=t1502
#[test]
fn parseopt_normalizes_arguments_without_a_repository() -> Result {
    let dir = tempdir()?;
    let spec =
        b"demo [options] [files...]\n--\na,all  show all\nb,bar=  required\nfoo?  optional\n";
    for flags in [
        vec![],
        vec!["--keep-dashdash"],
        vec!["--stop-at-non-option"],
        vec!["--stuck-long"],
    ] {
        let mut args = vec!["rev-parse", "--parseopt"];
        args.extend(flags);
        args.extend([
            "--",
            "--all",
            "-b",
            "one's",
            "--foo=two",
            "path",
            "-a",
            "--",
            "tail",
        ]);
        let run = |mut cmd: Command| -> Result<std::process::Output> {
            let mut child = cmd
                .current_dir(dir.path())
                .args(&args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            child
                .stdin
                .take()
                .ok_or("missing stdin pipe")?
                .write_all(spec)?;
            Ok(child.wait_with_output()?)
        };
        let expected = run(git_command(dir.path()))?;
        assert!(expected.status.success());
        let actual = run(Command::new(env!("CARGO_BIN_EXE_rgit")))?;
        assert_eq!(actual, expected, "{args:?}");
    }
    Ok(())
}

// upstream=t1503
// upstream=t1506
#[test]
fn verification_and_diagnostics() -> Result {
    let repo = fixture("sha1")?;
    let p = repo.path();
    for args in [
        &["rev-parse", "--verify", "--end-of-options", "HEAD"][..],
        &["rev-parse", "--verify", "--default", "HEAD"],
        &["rev-parse", "--verify", "--quiet", "unknown"],
        &["rev-parse", "--verify", "--quiet", "HEAD", "main"],
        &["rev-parse", "--verify", "--quiet", "HEAD^"],
        &["rev-parse", "--verify", "--quiet", "HEAD@{99}"],
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            "--not-real",
        ],
        &["rev-parse", "--verify", "unknown"],
        &["rev-parse", "HEAD:absent"],
        &["rev-parse", "unknown"],
    ] {
        let expected = git_command(p).args(args).env("LC_ALL", "C").output()?;
        let actual = rgit(p, args)?;
        assert_eq!(actual, expected, "{args:?}");
    }
    Ok(())
}

// upstream=t1511
#[test]
fn peeling_and_message_search() -> Result {
    let repo = fixture("sha256")?;
    let p = repo.path();
    commit(p, "a", "needle older", 1, 1)?;
    git(p, &["checkout", "other"])?;
    commit(p, "b", "needle newer", 2, 2)?;
    for name in [
        "v1^{commit}",
        "v1^{tree}",
        "main^{/needle}",
        "HEAD^{/^first}",
        "HEAD^{/needle}^",
        ":/needle",
        ":/^needle new",
        ":/!-needle",
    ] {
        same(p, &["rev-parse", "--verify", name])?;
    }
    same(p, &["rev-parse", "--quiet", "--verify", ":/unknown"])?;
    same(p, &["rev-list", "--count", "main^{/needle}"])?;
    Ok(())
}

// upstream=t1512
#[test]
fn prefix_collision_uses_object_kind() -> Result {
    let repo = tempdir()?;
    let p = repo.path();
    git(p, &["init", "-b", "main", "--object-format=sha1"])?;
    git(p, &["commit", "--allow-empty", "-m", "seed 16"])?;
    fs::write(p.join("blob"), "collision 311")?;
    let blob = git(p, &["hash-object", "-w", "blob"])?;
    let head = oid(p, "HEAD")?;
    let prefix = &head[..4];
    assert!(blob.stdout.starts_with(prefix.as_bytes()));
    same(p, &["rev-parse", "--quiet", "--verify", prefix])?;
    same(p, &["rev-parse", "--short=4", "HEAD"])?;
    same(p, &["rev-parse", &format!("--disambiguate={prefix}")])?;
    for kind in ["commit", "blob"] {
        git(p, &["config", "core.disambiguate", kind])?;
        same(p, &["rev-parse", "--verify", prefix])?;
    }
    Ok(())
}

// upstream=t1515
#[test]
fn outside_discovery() -> Result {
    let dir = tempdir()?;
    let p = dir.path();
    same(p, &["rev-parse", "--git-dir"])?;
    same(p, &["rev-parse", "--sq-quote", "a'b", "!"])?;
    same(p, &["rev-parse", "--local-env-vars"])?;
    git(p, &["init", "--separate-git-dir", "admin", "work"])?;
    same(p, &["rev-parse", "--resolve-git-dir", "work/.git"])?;
    same(p, &["rev-parse", "--resolve-git-dir", "admin"])?;
    Ok(())
}

// upstream=t6000
// upstream=t6003
// upstream=t6004
// upstream=t6005
#[test]
fn merge_order_paths_and_counts() -> Result {
    let repo = fixture("sha1")?;
    let p = repo.path();
    commit(p, "left", "a", 9, 3)?;
    commit(p, "left", "b", 10, 6)?;
    git(p, &["checkout", "other"])?;
    commit(p, "right", "c", 4, 7)?;
    git(p, &["checkout", "main"])?;
    let merge = git_command(p)
        .args(["merge", "--no-ff", "other", "-m", "join"])
        .env("GIT_COMMITTER_DATE", "@1767225620 +0000")
        .output()?;
    assert!(merge.status.success(), "{merge:?}");
    for order in ["--topo-order", "--date-order", "--author-date-order"] {
        same(p, &["rev-list", order, "HEAD"])?;
    }
    for path in ["left", "right", "file.txt", "absent"] {
        same(p, &["rev-list", "HEAD", "--", path])?;
    }
    same(
        p,
        &["rev-list", "--count", "--skip=1", "--max-count=2", "HEAD"],
    )?;
    same(
        p,
        &["rev-list", "--count", "--left-right", "HEAD^1...HEAD^2"],
    )?;
    same(p, &["rev-list", "--objects", "--no-object-names", "HEAD"])?;
    same(
        p,
        &[
            "rev-list",
            "--timestamp",
            "--left-right",
            "--format=%s",
            "HEAD^1...HEAD^2",
        ],
    )?;
    Ok(())
}

// upstream=t6001
#[test]
fn grafted_and_shallow_parents() -> Result {
    let repo = fixture("sha256")?;
    let p = repo.path();
    commit(p, "one", "middle", 1, 1)?;
    commit(p, "two", "end", 2, 2)?;
    let tip = oid(p, "HEAD")?;
    let base = oid(p, "HEAD~2")?;
    git(p, &["config", "advice.graftFileDeprecated", "false"])?;
    fs::create_dir_all(p.join(".git/info"))?;
    let graft = p.join(".git/info/grafts");
    fs::write(&graft, format!("{tip} {base}\n"))?;
    same(p, &["rev-list", "HEAD"])?;
    same(p, &["rev-list", "--parents", "HEAD"])?;
    fs::remove_file(graft)?;
    fs::write(p.join(".git/shallow"), format!("{}\n", oid(p, "HEAD^")?))?;
    same(p, &["rev-list", "--parents", "HEAD"])?;
    same(p, &["rev-list", "--count", "HEAD"])?;
    Ok(())
}

// upstream=t6006
#[test]
fn list_format_records() -> Result {
    let repo = fixture("sha1")?;
    let p = repo.path();
    commit(p, "two", "another subject", 1, 2)?;
    for flag in [
        "--pretty=oneline",
        "--oneline",
        "--pretty=medium",
        "--pretty=raw",
        "--format=%H %P %an <%ae> %at %s",
        "--pretty=format:%h%x09%s",
        "--pretty=format:%s%n",
    ] {
        same(p, &["rev-list", flag, "HEAD"])?;
    }
    same(
        p,
        &["rev-list", "--no-commit-header", "--format=%s", "HEAD"],
    )?;
    Ok(())
}

// upstream=t6007
#[test]
fn cherry_pick_file_equivalence() -> Result {
    let repo = fixture("sha1")?;
    let p = repo.path();
    commit(p, "shared", "identical", 1, 1)?;
    commit(p, "left", "left", 2, 2)?;
    git(p, &["checkout", "other"])?;
    commit(p, "shared", "identical", 3, 3)?;
    commit(p, "right", "right", 4, 4)?;
    for flag in ["--cherry-pick", "--cherry-mark"] {
        same(p, &["rev-list", "--left-right", flag, "main...other"])?;
        same(
            p,
            &[
                "rev-list",
                "--count",
                "--left-right",
                flag,
                "main...other",
                "--",
                "shared",
            ],
        )?;
    }
    Ok(())
}
