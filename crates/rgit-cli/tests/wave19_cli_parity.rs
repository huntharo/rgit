//! Wave 19 Lane 3 end-to-end CLI parity tests against C Git.

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn run(bin: &str, dir: &Path, args: &[&str], stdin: Option<&[u8]>) -> Result<Output> {
    let mut cmd = Command::new(bin);
    cmd.current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "W19 CLI")
        .env("GIT_AUTHOR_EMAIL", "w19@example.invalid")
        .env("GIT_COMMITTER_NAME", "W19 CLI")
        .env("GIT_COMMITTER_EMAIL", "w19@example.invalid")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.spawn()?;
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(bytes)?;
    }
    Ok(child.wait_with_output()?)
}

fn git(dir: &Path, args: &[&str], stdin: Option<&[u8]>) -> Result<Output> {
    let out = run("git", dir, args, stdin)?;
    if !out.status.success() {
        return Err(format!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(out)
}

fn rgit(dir: &Path, args: &[&str]) -> Result<Output> {
    let out = run(env!("CARGO_BIN_EXE_rgit"), dir, args, None)?;
    if !out.status.success() {
        return Err(format!(
            "rgit {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(out)
}

#[test]
fn w19_cli_tag_sort_branch_a_and_commit_graph_parity() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &["init", "-q", "-b", "main", "--object-format", hash],
            None,
        )?;
        let mut stream = Vec::new();
        stream.extend_from_slice(
            b"commit refs/heads/main\nmark :1\ncommitter W19 <w19@example.invalid> 1700000000 +0000\ndata 4\nc1\n\nM 100644 inline \"\xc3\xa9t\xc3\xa9/caf\xc3\xa9.txt\"\ndata 3\nhi\n",
        );
        for tag in [
            "v1.0.0",
            "v1.2.0",
            "v1.10.0",
            "v2.0.0-rc1",
            "v2.0.0",
            "v0.09",
        ] {
            writeln!(stream, "tag {tag}")?;
            writeln!(stream, "from :1")?;
            writeln!(stream, "tagger W19 <w19@example.invalid> 1700000001 +0000")?;
            writeln!(stream, "data 4\ntag\n")?;
        }
        writeln!(stream, "done")?;
        git(root, &["fast-import", "--quiet"], Some(&stream))?;
        let head = String::from_utf8(git(root, &["rev-parse", "HEAD"], None)?.stdout)?;
        let head = head.trim();
        git(root, &["update-ref", "refs/heads/feat", head], None)?;
        git(
            root,
            &["update-ref", "refs/remotes/origin/main", head],
            None,
        )?;
        git(
            root,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
            None,
        )?;
        git(root, &["repack", "-adbq"], None)?;
        git(root, &["pack-refs", "--all"], None)?;

        // 1. tag --sort=-v:refname exact CLI parity
        for args in [
            &["tag", "--sort=-v:refname"][..],
            &["tag", "--sort=v:refname"][..],
            &["tag", "-l", "--sort=-v:refname", "v1.*"][..],
            &["branch", "-a"][..],
            &["branch", "-r"][..],
            &[
                "rev-list",
                "--use-bitmap-index",
                "--count",
                "--objects",
                "--all",
            ][..],
        ] {
            let expected = git(root, args, None)?.stdout;
            let actual = rgit(root, args)?.stdout;
            assert_eq!(actual, expected, "{hash} {args:?}");
        }

        // 2. commit-graph write --reachable --changed-paths byte-for-byte parity (v1 default & -c v2)
        let cg = root.join(".git/objects/info/commit-graph");
        for extra in [&[][..], &["-c", "commitGraph.changedPathsVersion=2"][..]] {
            let _ = fs::remove_file(&cg);
            let mut argv = extra.to_vec();
            argv.extend(["commit-graph", "write", "--reachable", "--changed-paths"]);
            git(root, &argv, None)?;
            let expected = fs::read(&cg)?;
            fs::remove_file(&cg)?;
            rgit(root, &argv)?;
            let actual = fs::read(&cg)?;
            assert_eq!(actual, expected, "{hash} {extra:?}");
            git(root, &["commit-graph", "verify"], None)?;
        }
    }
    Ok(())
}
