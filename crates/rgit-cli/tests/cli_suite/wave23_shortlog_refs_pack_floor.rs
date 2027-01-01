//! Wave 23 Lane 4 CLI end-to-end Git-parity tests for shortlog, cherry,
//! tag peeling, and bounded `for-each-ref --count` across SHA-1/SHA-256 and
//! files/reftable backends.
#![forbid(unsafe_code)]

use crate::support::{Result, git, git_command};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

fn rgit_ok(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new(env!("CARGO_BIN_EXE_rgit"))
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .output()?;
    assert!(
        out.status.success(),
        "rgit {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}

fn fast_import(root: &Path, stream: &str) -> Result {
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    {
        let stdin = child.stdin.as_mut().ok_or("stdin")?;
        stdin.write_all(stream.as_bytes())?;
    }
    assert!(child.wait()?.success());
    Ok(())
}

fn bulk_refs(root: &Path, lines: &str) -> Result {
    let mut child = git_command(root)
        .args(["update-ref", "--stdin"])
        .stdin(Stdio::piped())
        .spawn()?;
    {
        let stdin = child.stdin.as_mut().ok_or("stdin")?;
        stdin.write_all(lines.as_bytes())?;
    }
    assert!(child.wait()?.success());
    Ok(())
}

#[test]
fn cli_shortlog_cherry_tag_peel_and_count_short_parity_dual_hash_backends() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let mut init = vec!["init", "-q", "-b", "main", "--object-format", hash];
            if backend == "reftable" {
                init.extend(["--ref-format", "reftable"]);
            }
            git(root, &init)?;
            git(root, &["config", "user.name", "Wave23"])?;
            git(root, &["config", "user.email", "wave23@example.invalid"])?;

            // Create 150 packed commits with .mailmap and Signed-off-by trailers.
            let mailmap = "Alice Canon <alice@canon.test> <a@old.test>\n";
            let mut stream = format!("blob\nmark :1\ndata {}\n{mailmap}\n", mailmap.len());
            for i in 0..150usize {
                let (name, email) = if i % 2 == 0 {
                    ("Old Alice", "a@old.test")
                } else {
                    ("Bob Dev", "bob@dev.test")
                };
                let ts = 1_710_000_000 + i * 30;
                let msg = format!(
                    "msg {i:03}\n\nSigned-off-by: {name} <{email}>\nSigned-off-by: Bob Dev <bob@dev.test>\n"
                );
                let body = format!("v{i}\n");
                stream.push_str(&format!(
                    "commit refs/heads/main\nauthor {name} <{email}> {ts} +0000\ncommitter {name} <{email}> {ts} +0000\ndata {}\n{msg}",
                    msg.len()
                ));
                if i == 0 {
                    stream.push_str("M 100644 :1 .mailmap\n");
                }
                stream.push_str(&format!(
                    "M 100644 inline file.txt\ndata {}\n{body}\n",
                    body.len()
                ));
            }
            fast_import(root, &stream)?;
            git(root, &["checkout", "-q", "main"])?;

            // Build divergent branch for cherry & rev-list --cherry-mark parity.
            git(root, &["checkout", "-qb", "side", "HEAD~3"])?;
            fs::write(root.join("side.txt"), b"side-a\n")?;
            git(root, &["add", "side.txt"])?;
            git(root, &["commit", "-qm", "side commit a"])?;
            let side_a = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
                .trim()
                .to_owned();
            fs::write(root.join("side.txt"), b"side-b\n")?;
            git(root, &["add", "side.txt"])?;
            git(root, &["commit", "-qm", "side commit b"])?;
            git(root, &["checkout", "-q", "main"])?;
            git(root, &["cherry-pick", &side_a])?;

            // Create annotated tags, colliding branch+tag name, and 300 packed refs.
            let main_oid = String::from_utf8(git(root, &["rev-parse", "main"])?.stdout)?
                .trim()
                .to_owned();
            git(root, &["tag", "-a", "-m", "v1", "v1.0-rc1", "main"])?;
            let tag_oid =
                String::from_utf8(git(root, &["rev-parse", "refs/tags/v1.0-rc1"])?.stdout)?
                    .trim()
                    .to_owned();
            let mut batch = String::new();
            batch.push_str(&format!("create refs/heads/ambig {main_oid}\n"));
            batch.push_str(&format!("create refs/tags/ambig {tag_oid}\n"));
            for i in 0..300 {
                batch.push_str(&format!("create refs/heads/r_{i:04} {main_oid}\n"));
            }
            bulk_refs(root, &batch)?;
            if backend == "files" {
                git(root, &["pack-refs", "--all"])?;
            }
            git(root, &["repack", "-adq"])?;
            git(
                root,
                &["commit-graph", "write", "--reachable", "--changed-paths"],
            )?;

            for args in [
                &["shortlog", "-sn", "main"][..],
                &["shortlog", "-sne", "main"][..],
                &["shortlog", "-sn", "--group=trailer:Signed-off-by", "main"][..],
                &["shortlog", "main~25..main"][..],
                &["cherry", "main", "side"][..],
                &["cherry", "-v", "main", "side"][..],
                &["rev-list", "--cherry-mark", "main...side"][..],
                &["rev-parse", "v1.0-rc1^{commit}"][..],
                &["rev-parse", "v1.0-rc1^{}"][..],
                &["rev-parse", "v1.0-rc1^{tree}"][..],
                &[
                    "for-each-ref",
                    "--format=%(objectname) %(*objectname) %(refname)",
                    "refs/tags/v1.0-rc1",
                ][..],
                &[
                    "tag",
                    "-l",
                    "--format=%(refname:short) %(*objectname)",
                    "v1.0-rc1",
                ][..],
                &[
                    "tag",
                    "-l",
                    "--format=%(refname:short) %(*objectname)",
                    "ambig",
                ][..],
                &["tag", "-l", "--points-at", "main"][..],
                &["for-each-ref", "--count=25"][..],
                &[
                    "for-each-ref",
                    "--count=25",
                    "--format=%(refname:short) %(objectname)",
                ][..],
            ] {
                let got = rgit_ok(root, args)?;
                let exp = git(root, args)?.stdout;
                assert_eq!(got, exp, "{hash}/{backend}: CLI parity for {args:?}");
            }
        }
    }
    Ok(())
}
