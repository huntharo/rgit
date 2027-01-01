use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use crate::support::{Result, git, git_command, rgit};

fn rgit_cmd(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rgit"));
    cmd.arg("-C")
        .arg(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS");
    cmd
}

fn run_with_stdin(mut cmd: Command, input: &[u8]) -> Result<std::process::Output> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input)?;
    }
    Ok(child.wait_with_output()?)
}

fn check_pack_stdout(root: &Path, extra_args: &[&str]) -> Result {
    let mut args = vec![
        "pack-objects",
        "--stdout",
        "--revs",
        "--all",
        "--use-bitmap-index",
        "-q",
    ];
    args.extend_from_slice(extra_args);
    let actual = rgit(root, &args)?;
    assert!(
        actual.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    let pack_path = root.join("w22_out.pack");
    fs::write(&pack_path, &actual.stdout)?;
    let idx = git(root, &["index-pack", "--strict", "w22_out.pack"])?;
    assert!(
        idx.status.success(),
        "index-pack failed: {}",
        String::from_utf8_lossy(&idx.stderr)
    );
    let report = git(root, &["verify-pack", "-v", "w22_out.idx"])?;
    let expected = git(
        root,
        &["rev-list", "--objects", "--all", "--no-object-names"],
    )?;
    let mut want: Vec<&[u8]> = expected
        .stdout
        .split(|&b| b == b'\n')
        .filter(|s| !s.is_empty())
        .collect();
    let hex_len = want.first().ok_or("non-empty rev-list")?.len();
    let mut got: Vec<&[u8]> = report
        .stdout
        .split(|&b| b == b'\n')
        .filter_map(|line| line.split(|&b| b == b' ').next())
        .filter(|tok| tok.len() == hex_len && tok.iter().all(u8::is_ascii_hexdigit))
        .collect();
    want.sort_unstable();
    got.sort_unstable();
    assert_eq!(got, want, "pack object set mismatch for {args:?}");
    fs::remove_file(&pack_path)?;
    fs::remove_file(root.join("w22_out.idx"))?;
    Ok(())
}

#[test]
fn fast_import_and_fast_export_cli_dual_hash_parity() -> Result {
    let mut stream = Vec::new();
    for i in 0..32 {
        let mark = i + 1;
        writeln!(stream, "commit refs/heads/main")?;
        writeln!(stream, "mark :{mark}")?;
        writeln!(
            stream,
            "committer W22 <w22@example.com> {} +0000",
            1_700_000_000 + i
        )?;
        let msg = format!("c{i}\n");
        writeln!(stream, "data {}", msg.len())?;
        stream.extend_from_slice(msg.as_bytes());
        let body = format!("body-{i}\n");
        writeln!(stream, "M 100644 inline f{}.txt", i % 8)?;
        writeln!(stream, "data {}", body.len())?;
        stream.extend_from_slice(body.as_bytes());
    }
    stream.extend_from_slice(b"done\n");

    for format in ["sha1", "sha256"] {
        let rgit_repo = tempfile::tempdir()?;
        let git_repo = tempfile::tempdir()?;
        git(
            rgit_repo.path(),
            &["init", "--bare", "-q", "--object-format", format],
        )?;
        git(
            git_repo.path(),
            &["init", "--bare", "-q", "--object-format", format],
        )?;

        let r_imp = run_with_stdin(
            {
                let mut c = rgit_cmd(rgit_repo.path());
                c.args(["fast-import", "--quiet"]);
                c
            },
            &stream,
        )?;
        assert!(
            r_imp.status.success(),
            "rgit fast-import failed ({format}): {}",
            String::from_utf8_lossy(&r_imp.stderr)
        );
        let g_imp = run_with_stdin(
            {
                let mut c = git_command(git_repo.path());
                c.args(["fast-import", "--quiet"]);
                c
            },
            &stream,
        )?;
        assert!(g_imp.status.success());

        assert_eq!(
            git(rgit_repo.path(), &["rev-parse", "refs/heads/main"])?.stdout,
            git(git_repo.path(), &["rev-parse", "refs/heads/main"])?.stdout,
            "imported tip mismatch ({format})"
        );
        assert!(
            git(rgit_repo.path(), &["fsck", "--strict"])?
                .status
                .success()
        );

        // Round-trip fast-export --all through C Git fast-import.
        let r_exp = rgit(rgit_repo.path(), &["fast-export", "--all"])?;
        assert!(
            r_exp.status.success(),
            "rgit fast-export failed ({format}): {}",
            String::from_utf8_lossy(&r_exp.stderr)
        );
        let roundtrip = tempfile::tempdir()?;
        git(
            roundtrip.path(),
            &["init", "--bare", "-q", "--object-format", format],
        )?;
        let rt_imp = run_with_stdin(
            {
                let mut c = git_command(roundtrip.path());
                c.args(["fast-import", "--quiet"]);
                c
            },
            &r_exp.stdout,
        )?;
        assert!(rt_imp.status.success());
        assert_eq!(
            git(roundtrip.path(), &["rev-parse", "refs/heads/main"])?.stdout,
            git(git_repo.path(), &["rev-parse", "refs/heads/main"])?.stdout,
            "fast-export round-trip mismatch ({format})"
        );
    }
    Ok(())
}

#[test]
fn repack_adf_and_bitmap_pack_objects_dual_hash_and_corrupt_rejection() -> Result {
    for format in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &["init", "-q", "-b", "main", "--object-format", format],
        )?;
        git(root, &["config", "gc.auto", "0"])?;
        git(root, &["config", "maintenance.auto", "false"])?;
        git(root, &["config", "user.name", "Wave22"])?;
        git(root, &["config", "user.email", "w22@example.com"])?;
        for i in 0..24 {
            fs::write(
                root.join(format!("doc{}.txt", i % 6)),
                format!("{}line-{i}\n", "shared prefix text ".repeat(32)),
            )?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", &format!("c{i}")])?;
        }

        // Exercise rgit repack -adfq then single-pack bitmap pack-objects (both REF & OFS delta modes).
        let rep = rgit(root, &["repack", "-adfq"])?;
        assert!(
            rep.status.success(),
            "repack -adfq failed ({format}): {}",
            String::from_utf8_lossy(&rep.stderr)
        );
        assert!(git(root, &["fsck", "--strict"])?.status.success());
        git(root, &["repack", "-adqb"])?;
        check_pack_stdout(root, &[])?;
        check_pack_stdout(root, &["--delta-base-offset"])?;

        // Corrupt a pack byte and verify zero unverified bytes escape direct stdout path.
        let pack = fs::read_dir(root.join(".git/objects/pack"))?
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|ext| ext == "pack"))
            .ok_or("missing fixture pack")?;
        let mut bytes = fs::read(&pack)?;
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0x40;
        let backup = root.join("orig.pack");
        fs::rename(&pack, &backup)?;
        fs::write(&pack, &bytes)?;
        let failed = rgit(
            root,
            &[
                "pack-objects",
                "--stdout",
                "--revs",
                "--all",
                "--use-bitmap-index",
                "-q",
            ],
        )?;
        assert!(
            !failed.status.success(),
            "corrupt pack must fail ({format})"
        );
        assert!(
            failed.stdout.is_empty(),
            "corrupt pack leaked {} bytes on stdout ({format})",
            failed.stdout.len()
        );
        fs::remove_file(&pack)?;
        fs::rename(&backup, &pack)?;

        // Also exercise multi-pack MIDX + bitmap reuse (pack_batches + direct emit_chunks).
        for p in 0..3 {
            fs::write(
                root.join(format!("extra-{p}.txt")),
                format!("extra-pack-{p}\n"),
            )?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", &format!("extra {p}")])?;
            git(root, &["repack", "-dq"])?;
        }
        git(root, &["multi-pack-index", "write", "--bitmap"])?;
        check_pack_stdout(root, &[])?;
        check_pack_stdout(root, &["--delta-base-offset"])?;

        // Corrupt one pack in the MIDX set and verify zero bytes escape direct emit_chunks.
        let mut midx_bytes = fs::read(&pack)?;
        let mid_idx = midx_bytes.len() / 2;
        midx_bytes[mid_idx] ^= 0x20;
        fs::rename(&pack, &backup)?;
        fs::write(&pack, &midx_bytes)?;
        let midx_failed = rgit(
            root,
            &[
                "pack-objects",
                "--stdout",
                "--revs",
                "--all",
                "--use-bitmap-index",
                "-q",
            ],
        )?;
        assert!(
            !midx_failed.status.success(),
            "corrupt MIDX pack must fail ({format})"
        );
        assert!(
            midx_failed.stdout.is_empty(),
            "corrupt MIDX pack leaked {} bytes on stdout ({format})",
            midx_failed.stdout.len()
        );
        fs::remove_file(&pack)?;
        fs::rename(&backup, &pack)?;
    }
    Ok(())
}

#[test]
fn cat_file_batch_check_and_count_objects_verbose_dual_hash_parity() -> Result {
    for format in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(
            root,
            &["init", "-q", "-b", "main", "--object-format", format],
        )?;
        git(root, &["config", "gc.auto", "0"])?;
        git(root, &["config", "maintenance.auto", "false"])?;
        git(root, &["config", "user.name", "Wave22"])?;
        git(root, &["config", "user.email", "w22@example.com"])?;
        for i in 0..32 {
            fs::write(root.join(format!("p{i}.txt")), format!("packed-{i}\n"))?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "init"])?;
        git(root, &["repack", "-adq"])?;

        for i in 0..40 {
            fs::write(root.join("scratch"), format!("loose-{i}\n"))?;
            git(root, &["hash-object", "-w", "scratch"])?;
        }
        // Duplicate one packed blob as loose so prune-packable > 0.
        git(root, &["hash-object", "-w", "p0.txt"])?;

        // Build batch-check input with valid OIDs, uppercase hex, duplicates, missing & null OID.
        let all_ids = String::from_utf8(
            git(
                root,
                &[
                    "cat-file",
                    "--batch-all-objects",
                    "--batch-check=%(objectname)",
                ],
            )?
            .stdout,
        )?;
        let mut batch_in = Vec::new();
        for (i, line) in all_ids.lines().enumerate() {
            if i % 3 == 0 {
                writeln!(batch_in, "{}", line.to_ascii_uppercase())?;
            } else {
                writeln!(batch_in, "{line}")?;
            }
            if i < 3 {
                writeln!(batch_in, "{line}")?;
            }
        }
        let hex_len = all_ids.lines().next().ok_or("missing oid")?.len();
        writeln!(batch_in, "{}", "0".repeat(hex_len))?;
        writeln!(batch_in, "{}", "f".repeat(hex_len))?;

        for args in [
            &["cat-file", "--batch-check"][..],
            &[
                "cat-file",
                "--batch-check=%(objecttype) %(objectname) %(objectsize)",
            ][..],
        ] {
            let r_out = run_with_stdin(
                {
                    let mut c = rgit_cmd(root);
                    c.args(args);
                    c
                },
                &batch_in,
            )?;
            let g_out = run_with_stdin(
                {
                    let mut c = git_command(root);
                    c.args(args);
                    c
                },
                &batch_in,
            )?;
            assert!(
                r_out.status.success(),
                "{args:?} failed ({format}): {}",
                String::from_utf8_lossy(&r_out.stderr)
            );
            assert_eq!(
                r_out.stdout, g_out.stdout,
                "stdout mismatch {args:?} ({format})"
            );
        }

        // Exact count-objects -v parity across all fields.
        let r_co = rgit(root, &["count-objects", "-v"])?;
        let g_co = git(root, &["count-objects", "-v"])?;
        assert!(r_co.status.success());
        assert_eq!(
            r_co.stdout, g_co.stdout,
            "count-objects -v mismatch ({format})"
        );
    }
    Ok(())
}
