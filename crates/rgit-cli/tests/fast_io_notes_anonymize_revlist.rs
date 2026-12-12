use crate::{
    support::{Result, git, rgit, same},
    wave6_support::{
        Driver::{Git, Rgit},
        init, run, success,
    },
};
use std::{fs, path::Path};

const IMPORT: &[&str] = &["fast-import", "--quiet", "--done"];
const NOTES: &str = "refs/notes/commits";
const IDENT: &str = "committer Private <private@example.invalid> 1700000000 +0000";

fn oid(root: &Path, name: &str) -> Result<String> {
    Ok(String::from_utf8(git(root, &["rev-parse", name])?.stdout)?
        .trim()
        .to_owned())
}

fn notes(target: &str) -> String {
    format!("commit {NOTES}\n{IDENT}\ndata 4\nnote\nN inline {target}\ndata 5\nhello\n\ndone\n")
}

// upstream=t9301
#[test]
fn notes_fanout_matches_git() -> Result {
    use std::fmt::Write;
    for (hash, backend) in [("sha1", "files"), ("sha256", "reftable")] {
        let expected = tempfile::tempdir()?;
        let actual = tempfile::tempdir()?;
        let (a, b) = (expected.path(), actual.path());
        if !init(a, hash, backend)? || !init(b, hash, backend)? {
            continue;
        }
        let mut stream = String::new();
        for i in 1..=256 {
            writeln!(
                stream,
                "commit refs/heads/topic\nmark :{i}\n{IDENT}\ndata 1\nx\n"
            )?;
        }
        writeln!(
            stream,
            "blob\nmark :300\ndata 4\ntest\ncommit {NOTES}\n{IDENT}\ndata 1\nx"
        )?;
        for i in 1..=255 {
            writeln!(stream, "N :300 :{i}")?;
        }
        writeln!(
            stream,
            "\ncommit {NOTES}\n{IDENT}\ndata 1\ny\nN inline :256\ndata 3\nabc\n\ndone"
        )?;
        success(Git, a, IMPORT, stream.as_bytes())?;
        success(Rgit, b, IMPORT, stream.as_bytes())?;
        assert_eq!(oid(a, NOTES)?, oid(b, NOTES)?);
        let target = oid(a, "topic")?;
        let blob = oid(a, "HEAD:tracked")?;
        let update = format!(
            "commit {NOTES}\n{IDENT}\ndata 1\nz\nfrom {NOTES}^0\nN {blob} {target}\nN {} {}\n\ndone\n",
            "0".repeat(target.len()),
            oid(a, "topic~1")?
        );
        for (driver, root) in [(Git, a), (Rgit, b)] {
            success(driver, root, IMPORT, update.as_bytes())?;
            assert_eq!(git(root, &["notes", "show", "topic"])?.stdout, b"base\n");
            git(root, &["fsck", "--strict"])?;
        }
        assert_eq!(oid(a, NOTES)?, oid(b, NOTES)?);
    }
    Ok(())
}

// upstream=t9301
#[test]
fn invalid_notes_preserve_objects_and_refs() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root, "sha1", "files")?;
    let before = git(root, &["show-ref"])?.stdout;
    for cmd in [
        "N :1 :1",
        "N :2 HEAD",
        "N HEAD HEAD",
        "N inline HEAD\ndata 8\nbad",
    ] {
        let stream = format!(
            "blob\nmark :1\ndata 3\nnew\ncommit {NOTES}\n{IDENT}\ndata 1\nx\n{cmd}\n\ndone\n"
        );
        assert!(!run(Rgit, root, IMPORT, stream.as_bytes())?.status.success());
        assert_eq!(git(root, &["show-ref"])?.stdout, before);
        assert_eq!(fs::read_dir(root.join(".git/objects/pack"))?.count(), 0);
    }
    Ok(())
}

// upstream=t9304
#[test]
fn optional_marks_validate_and_reuse() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root, "sha256", "files")?;
    let args = [
        "fast-import",
        "--quiet",
        "--import-marks-if-exists=marks",
        "--export-marks=marks",
    ];
    assert!(
        !run(
            Rgit,
            root,
            &["fast-import", "--import-marks=marks"],
            b"done\n"
        )?
        .status
        .success()
    );
    success(Rgit, root, &args, b"blob\nmark :1\ndata 3\none\ndone\n")?;
    let id = oid(root, "HEAD")?;
    let stream = format!("commit {NOTES}\n{IDENT}\ndata 1\nx\nN :1 {id}\n\ndone\n");
    success(Rgit, root, &args, stream.as_bytes())?;
    assert_eq!(git(root, &["notes", "show"])?.stdout, b"one");
    for bad in [
        "broken\n".into(),
        format!(":0 {id}\n"),
        format!(":1 {id}"),
        format!(":1 {id}\n:1 {id}\n"),
        format!(":1 {}\n", "1".repeat(id.len())),
    ] {
        fs::write(root.join("marks"), &bad)?;
        assert!(!run(Rgit, root, &args, b"done\n")?.status.success());
        assert_eq!(fs::read_to_string(root.join("marks"))?, bad);
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn notes_recover_at_publication_cuts() -> Result {
    use crate::{
        lifecycle_support::crash,
        wave6_support::{command, pipe},
    };
    for (cut, packed, published) in [
        ("fast-import.before-publication", false, false),
        ("transport.refs-locked", false, false),
        ("transport.pack-before-index", false, false),
        ("fast-import.objects-published", true, false),
        ("fast-import.refs-published", true, true),
    ] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root, "sha1", "files")?;
        let stream = notes(&oid(root, "HEAD")?);
        let mut cmd = command(Rgit, root);
        cmd.args(IMPORT);
        crash::with_failpoint(&mut cmd, &format!("{cut}:abort"));
        crash::expect_abort(&pipe(&mut cmd, stream.as_bytes())?, cut)?;
        assert_eq!(
            root.join(".git/refs/notes/commits").exists(),
            published,
            "{cut}"
        );
        assert_eq!(
            fs::read_dir(root.join(".git/objects/pack"))?
                .flatten()
                .any(|e| e.path().extension().is_some_and(|ext| ext == "idx")),
            packed,
            "{cut}"
        );
        git(root, &["fsck", "--strict"])?;
        for path in [".git/packed-refs.lock", ".git/refs/notes/commits.lock"] {
            let lock = root.join(path);
            if lock.exists() {
                fs::remove_file(lock)?;
            }
        }
        // The interrupted child is the only writer in this fresh fixture.
        if cut == "transport.pack-before-index" {
            for entry in fs::read_dir(root.join(".git/objects/pack"))? {
                let path = entry?.path();
                if path.extension().is_some_and(|ext| ext == "lock") {
                    fs::remove_file(path)?;
                }
            }
        }
        if !published {
            let lock = root.join(".git/refs/notes/commits.lock");
            fs::create_dir_all(root.join(".git/refs/notes"))?;
            fs::write(&lock, "foreign")?;
            assert!(!run(Rgit, root, IMPORT, stream.as_bytes())?.status.success());
            assert_eq!(fs::read(&lock)?, b"foreign");
            fs::remove_file(lock)?;
            success(Rgit, root, IMPORT, stream.as_bytes())?;
        }
        assert_eq!(git(root, &["notes", "show"])?.stdout, b"hello");
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_live_and_final_unmap_notes() -> Result {
    for phase in ["live", "final-unmap"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root, "sha1", "files")?;
        let original = vec![b'x'; 8192];
        fs::write(root.join("mapped"), &original)?;
        git(root, &["add", "mapped"])?;
        git(root, &["commit", "-m", "baseline"])?;
        let stream = root.join(".git/notes-input");
        fs::write(&stream, notes(&oid(root, "HEAD")?))?;
        let helper = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/lifecycle_support/apfs_write_gate.py");
        let output = std::process::Command::new("python3")
            .arg("-I")
            .arg(helper)
            .arg(root)
            .arg(phase)
            .env("RGIT_TEST_APFS_STDIN", stream)
            .args(["::command::", env!("CARGO_BIN_EXE_rgit"), "-C"])
            .arg(root)
            .args(IMPORT)
            .output()?;
        let log = String::from_utf8(output.stdout)?;
        if log.contains("STATUS SKIP") && std::env::var_os("CI").is_none() {
            eprintln!("{log}");
            continue;
        }
        assert!(
            output.status.success() && log.contains("STATUS PASS") && log.contains("RESULT 0 "),
            "{log} {:?}",
            output.stderr
        );
        assert_eq!(
            fs::read(root.join("mapped"))?,
            vec![b'x' ^ 1; original.len()]
        );
        assert_eq!(git(root, &["show", "HEAD:mapped"])?.stdout, original);
        assert_eq!(git(root, &["notes", "show"])?.stdout, b"hello");
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

// upstream=t9351
#[test]
fn anonymized_stream_round_trips() -> Result {
    for hash in ["sha1", "sha256"] {
        let src = tempfile::tempdir()?;
        let src = src.path();
        init(src, hash, "files")?;
        git(src, &["branch", "-m", "private/secret"])?;
        fs::create_dir(src.join("secret"))?;
        fs::write(src.join("secret/secret"), b"confidential\0\xff")?;
        git(src, &["add", "secret"])?;
        git(src, &["commit", "-m", "sensitive"])?;
        git(src, &["tag", "-a", "private/label", "-m", "classified"])?;
        git(src, &["mv", "secret/secret", "private"])?;
        git(src, &["commit", "-m", "sensitive"])?;
        let args = ["fast-export", "--all", "--anonymize"];
        let bytes = success(Rgit, src, &args, b"")?;
        assert_eq!(bytes, success(Rgit, src, &args, b"")?);
        let stream = std::str::from_utf8(&bytes)?;
        for token in [
            "private",
            "secret",
            "label",
            "confidential",
            "sensitive",
            "classified",
            "Test",
            "test@example.invalid",
            "tracked",
        ] {
            assert!(!stream.contains(token), "{token} leaked: {stream}");
        }
        assert_eq!(stream.matches("User 0 <user0@example.com>").count(), 7);
        assert_eq!(stream.matches("subject 1\n").count(), 2);
        assert!(stream.contains("refs/heads/ref0/ref1") && stream.contains("tag ref0/ref2"));
        assert!(stream.contains("D \"path1/path1\""));
        assert_eq!(stream.matches("anonymous blob ").count(), 2);
        let names_only = String::from_utf8(success(
            Rgit,
            src,
            &["fast-export", "--all", "--anonymize", "--no-data"],
            b"",
        )?)?;
        assert!(!names_only.contains(&oid(src, "HEAD:private")?));
        assert!(!names_only.contains("anonymous blob"));
        let mut refs = Vec::new();
        for driver in [Git, Rgit] {
            let dst = tempfile::tempdir()?;
            let dst = dst.path();
            git(dst, &["init", "-b", "main", "--object-format", hash])?;
            success(driver, dst, &["fast-import", "--quiet"], &bytes)?;
            git(dst, &["fsck", "--strict"])?;
            assert_eq!(git(dst, &["rev-list", "--count", "--all"])?.stdout, b"3\n");
            refs.push(git(dst, &["show-ref"])?.stdout);
        }
        assert_eq!(refs[0], refs[1]);
    }
    Ok(())
}

// upstream=t6002
#[test]
fn bisect_linear_and_variables_match_git() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root, "sha1", "files")?;
    let mut stream = String::new();
    for _ in 0..23 {
        stream.push_str(&format!("commit refs/heads/chain\n{IDENT}\ndata 1\nx\n\n"));
    }
    stream.push_str("done\n");
    success(Git, root, IMPORT, stream.as_bytes())?;
    same(root, &["rev-list", "--bisect"])?;
    for n in [0, 1, 2, 3, 4, 5, 6, 7, 10, 11, 21, 22] {
        let range = format!("chain~{n}..chain");
        same(root, &["rev-list", "--bisect", &range])?;
        same(root, &["rev-list", "--bisect-vars", &range])?;
        same(root, &["rev-list", "--bisect-vars", "--bisect-all", &range])?;
    }
    git(root, &["update-ref", "refs/bisect/bad", "chain"])?;
    let good = oid(root, "chain~8")?;
    git(
        root,
        &["update-ref", &format!("refs/bisect/good-{good}"), &good],
    )?;
    same(root, &["rev-list", "--bisect"])?;
    same(root, &["rev-list", "--bisect", "--bisect-vars"])?;
    Ok(())
}

// upstream=t6002
#[test]
fn bisect_merge_distances_match_git() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root, hash, "files")?;
        git(root, &["branch", "side"])?;
        git(root, &["commit", "--allow-empty", "-m", "left"])?;
        git(root, &["checkout", "side"])?;
        git(root, &["commit", "--allow-empty", "-m", "right"])?;
        git(root, &["checkout", "main"])?;
        git(root, &["merge", "--no-ff", "side", "-m", "merge"])?;
        git(root, &["tag", "-a", "release", "-m", "tag"])?;
        git(root, &["commit", "--allow-empty", "-m", "last"])?;
        for flag in ["--bisect", "--bisect-all", "--bisect-vars"] {
            same(root, &["rev-list", flag, "HEAD"])?;
            same(root, &["rev-list", flag, "HEAD~3..HEAD"])?;
            same(root, &["rev-list", flag, "--first-parent", "HEAD"])?;
        }
    }
    Ok(())
}

// upstream=t0410
#[test]
fn promisor_gaps_require_marked_pack_links() -> Result {
    for hash in ["sha1", "sha256"] {
        let source = tempfile::tempdir()?;
        let dst = tempfile::tempdir()?;
        let (source, dst) = (source.path(), dst.path());
        init(source, hash, "files")?;
        git(dst, &["init", "-b", "main", "--object-format", hash])?;
        let pack = success(
            Git,
            source,
            &["pack-objects", "--stdout", "--revs", "--filter=blob:none"],
            b"HEAD\n",
        )?;
        success(Git, dst, &["index-pack", "--stdin", "--promisor"], &pack)?;
        git(
            dst,
            &["update-ref", "refs/heads/main", &oid(source, "HEAD")?],
        )?;
        let args = ["rev-list", "--objects", "--missing=allow-promisor", "HEAD"];
        assert_eq!(rgit(dst, &args)?.status.code(), Some(128));
        git(dst, &["config", "remote.origin.promisor", "true"])?;
        for action in [
            "--missing=allow-promisor",
            "--missing=print",
            "--missing=allow-any",
        ] {
            same(dst, &["rev-list", "--objects", action, "HEAD"])?;
        }
        assert!(
            !rgit(dst, &["rev-list", "--objects", "--missing=error", "HEAD"])?
                .status
                .success()
        );
        // A loose commit can still refer to the same promised blob, plus
        // an unrelated absent blob with no witness in the marked pack.
        let unexpected = "1".repeat(oid(source, "HEAD")?.len());
        let tree = format!(
            "100644 blob {}\ttracked\n100644 blob {unexpected}\tunexpected\n",
            oid(source, "HEAD:tracked")?
        );
        let tree = String::from_utf8(success(
            Git,
            dst,
            &["mktree", "--missing"],
            tree.as_bytes(),
        )?)?;
        let tip = String::from_utf8(success(
            Git,
            dst,
            &["commit-tree", tree.trim(), "-p", "HEAD"],
            b"extra\n",
        )?)?;
        git(dst, &["update-ref", "refs/heads/main", tip.trim()])?;
        for driver in [Git, Rgit] {
            let output = run(driver, dst, &args, b"")?;
            assert_eq!(output.status.code(), Some(128));
            assert!(
                String::from_utf8_lossy(&output.stderr).contains(&unexpected),
                "{output:?}"
            );
        }
        same(
            dst,
            &["rev-list", "--objects", "--missing=allow-any", "HEAD"],
        )?;
    }
    Ok(())
}

// upstream=t0410
#[test]
fn missing_commit_and_explicit_oid_match_git() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init(root, "sha1", "files")?;
    let parent = oid(root, "HEAD")?;
    git(root, &["commit", "--allow-empty", "-m", "child"])?;
    fs::remove_file(
        root.join(".git/objects")
            .join(&parent[..2])
            .join(&parent[2..]),
    )?;
    for mode in ["--missing=allow-any", "--missing=print"] {
        same(root, &["rev-list", mode, "HEAD"])?;
        same(root, &["rev-list", mode, &parent])?;
    }
    for mode in ["--missing=error", "--missing=allow-promisor"] {
        for driver in [Git, Rgit] {
            assert_eq!(
                run(driver, root, &["rev-list", mode, "HEAD"], b"")?
                    .status
                    .code(),
                Some(128)
            );
        }
    }
    Ok(())
}
