//! Wave 20 Lane 2 CLI parity tests for clone --reference (single/multi-pack
//! without bitmaps), shared-alternate `--filter=tree:0`, and 1-commit
//! maintenance `fetch`/`push` against C Git.

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use crate::support::{Result, git, rgit};

fn fast_import(root: &Path, stream: &[u8]) -> Result {
    let mut child = Command::new("git")
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env("GIT_CONFIG_COUNT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stream)?;
    }
    let output = child.wait_with_output()?;
    assert!(
        output.status.success(),
        "fast-import: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn cli_clone_reference_no_bitmap_and_multipack_match_git() -> Result {
    for fmt in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let src = root.join("src");
        fs::create_dir_all(&src)?;
        git(&src, &["init", "-qb", "main", "--object-format", fmt])?;
        for i in 0..12 {
            fs::write(src.join(format!("f{}.txt", i % 4)), format!("v{i}\n"))?;
            git(&src, &["add", "."])?;
            git(&src, &["commit", "-qm", &format!("c{i}")])?;
            if i % 4 == 3 {
                git(&src, &["repack", "-dq"])?;
            }
        }
        git(&src, &["pack-refs", "--all"])?;
        let src_str = src.to_str().ok_or("src")?;

        let rgit_dst = root.join("rgit-dst");
        let git_dst = root.join("git-dst");
        let out = rgit(
            root,
            &[
                "clone",
                "-q",
                "--no-checkout",
                "--reference",
                src_str,
                src_str,
                rgit_dst.to_str().ok_or("rgit-dst")?,
            ],
        )?;
        assert!(out.status.success(), "{fmt}: {out:?}");
        git(
            root,
            &[
                "clone",
                "-q",
                "--no-checkout",
                "--reference",
                src_str,
                src_str,
                git_dst.to_str().ok_or("git-dst")?,
            ],
        )?;
        assert_eq!(fs::read_dir(rgit_dst.join(".git/objects/pack"))?.count(), 0);
        assert_eq!(
            git(&rgit_dst, &["show-ref"])?.stdout,
            git(&git_dst, &["show-ref"])?.stdout,
            "{fmt}"
        );
        git(&rgit_dst, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn cli_clone_filter_tree0_shared_alternate_matches_git() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let base = root.join("base");
    fs::create_dir_all(&base)?;
    git(&base, &["init", "-qb", "main", "--object-format=sha1"])?;
    let mut stream = Vec::new();
    for i in 1..=64usize {
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{i}\nauthor W20 <w20@example.invalid> {} +0000\ncommitter W20 <w20@example.invalid> {} +0000\ndata 4\nc{i:03}",
            1_700_000_000 + i,
            1_700_000_000 + i,
        )?;
        if i > 1 {
            writeln!(stream, "from :{}", i - 1)?;
        }
        let body = format!("body {i}\n");
        writeln!(stream, "M 100644 inline a.txt\ndata {}", body.len())?;
        stream.write_all(body.as_bytes())?;
    }
    writeln!(stream, "done")?;
    fast_import(&base, &stream)?;
    git(&base, &["repack", "-adq"])?;
    git(&base, &["commit-graph", "write", "--reachable"])?;

    let shared = root.join("shared.git");
    git(
        root,
        &[
            "clone",
            "-q",
            "--bare",
            "--shared",
            base.to_str().ok_or("base")?,
            shared.to_str().ok_or("shared")?,
        ],
    )?;
    git(&shared, &["config", "uploadpack.allowFilter", "true"])?;
    let uri = crate::transport_local::file_url(&shared)?;

    let rgit_dst = root.join("rgit-tree0");
    let git_dst = root.join("git-tree0");
    let out = rgit(
        root,
        &[
            "clone",
            "-q",
            "--no-checkout",
            "--filter=tree:0",
            &uri,
            rgit_dst.to_str().ok_or("rgit-tree0")?,
        ],
    )?;
    assert!(out.status.success(), "{out:?}");
    git(
        root,
        &[
            "clone",
            "-q",
            "--no-checkout",
            "--filter=tree:0",
            &uri,
            git_dst.to_str().ok_or("git-tree0")?,
        ],
    )?;
    assert_eq!(
        git(&rgit_dst, &["rev-parse", "HEAD"])?.stdout,
        git(&git_dst, &["rev-parse", "HEAD"])?.stdout,
    );
    assert_eq!(
        git(&rgit_dst, &["rev-list", "--count", "HEAD"])?.stdout,
        git(&git_dst, &["rev-list", "--count", "HEAD"])?.stdout,
    );
    assert!(
        fs::read_dir(rgit_dst.join(".git/objects/pack"))?
            .filter_map(|e| e.ok())
            .any(|e| e.path().extension().is_some_and(|ext| ext == "promisor"))
    );
    Ok(())
}

#[test]
fn cli_maintenance_fetch_and_push_1commit_match_git_with_many_tags() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let seed = root.join("seed");
    fs::create_dir_all(&seed)?;
    git(&seed, &["init", "-qb", "main", "--object-format=sha1"])?;
    let mut stream = Vec::new();
    for i in 1..=96usize {
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{i}\nauthor W20 <w20@example.invalid> {} +0000\ncommitter W20 <w20@example.invalid> {} +0000\ndata 4\nc{i:03}",
            1_700_000_000 + i,
            1_700_000_000 + i,
        )?;
        if i > 1 {
            writeln!(stream, "from :{}", i - 1)?;
        }
        let body = format!("f {i}\n");
        writeln!(stream, "M 100644 inline a.txt\ndata {}", body.len())?;
        stream.write_all(body.as_bytes())?;
        writeln!(
            stream,
            "tag v{i:04}\nfrom :{i}\ntagger W20 <w20@example.invalid> {} +0000\ndata 4\nt{i:03}",
            1_700_000_000 + i,
        )?;
    }
    writeln!(stream, "done")?;
    fast_import(&seed, &stream)?;
    git(&seed, &["repack", "-adq"])?;
    git(&seed, &["pack-refs", "--all"])?;

    let sender = root.join("sender");
    let rx_rgit_fetch = root.join("rx-rgit-fetch");
    let rx_git_fetch = root.join("rx-git-fetch");
    let rx_rgit_push = root.join("rx-rgit-push");
    let rx_git_push = root.join("rx-git-push");
    for d in [
        &sender,
        &rx_rgit_fetch,
        &rx_git_fetch,
        &rx_rgit_push,
        &rx_git_push,
    ] {
        git(
            root,
            &[
                "clone",
                "-ql",
                "--bare",
                seed.to_str().ok_or("seed")?,
                d.to_str().ok_or("d")?,
            ],
        )?;
    }
    let head = String::from_utf8(git(&sender, &["rev-parse", "HEAD"])?.stdout)?;
    let head = head.trim();
    git(&sender, &["read-tree", head])?;
    let blob = {
        let mut child = Command::new("git")
            .current_dir(&sender)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
            .args(["hash-object", "-w", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(b"new\n")?;
        }
        String::from_utf8(child.wait_with_output()?.stdout)?
            .trim()
            .to_owned()
    };
    git(
        &sender,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{blob},ledger-new.txt"),
        ],
    )?;
    let tree = String::from_utf8(git(&sender, &["write-tree"])?.stdout)?;
    let tip = String::from_utf8(
        git(
            &sender,
            &["commit-tree", tree.trim(), "-p", head, "-m", "ledger"],
        )?
        .stdout,
    )?;
    git(&sender, &["update-ref", "refs/heads/ledger", tip.trim()])?;

    let rf = rgit(
        &rx_rgit_fetch,
        &[
            "fetch",
            "-q",
            "../sender",
            "refs/heads/ledger:refs/heads/ledger",
        ],
    )?;
    assert!(rf.status.success(), "{rf:?}");
    git(
        &rx_git_fetch,
        &[
            "fetch",
            "-q",
            "../sender",
            "refs/heads/ledger:refs/heads/ledger",
        ],
    )?;
    assert_eq!(
        git(&rx_rgit_fetch, &["for-each-ref"])?.stdout,
        git(&rx_git_fetch, &["for-each-ref"])?.stdout,
    );
    git(&rx_rgit_fetch, &["fsck", "--strict"])?;

    let rp = rgit(
        &sender,
        &[
            "push",
            "-q",
            "../rx-rgit-push",
            "refs/heads/ledger:refs/heads/ledger",
        ],
    )?;
    assert!(rp.status.success(), "{rp:?}");
    git(
        &sender,
        &[
            "push",
            "-q",
            "../rx-git-push",
            "refs/heads/ledger:refs/heads/ledger",
        ],
    )?;
    assert_eq!(
        git(&rx_rgit_push, &["for-each-ref"])?.stdout,
        git(&rx_git_push, &["for-each-ref"])?.stdout,
    );
    git(&rx_rgit_push, &["fsck", "--strict"])?;
    Ok(())
}
