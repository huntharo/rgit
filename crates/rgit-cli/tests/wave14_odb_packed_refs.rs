//! Wave 14 Lane 4 CLI parity tests (`PWR-1150`, `PWR-1151`, `PWR-1158`).

use crate::support::{Result, git, git_command, same};
use rgit_core::store::{
    hotpath_counters,
    odb::{odb_perf_counters, reset_odb_perf_counters},
    reset_hotpath_counters,
};
use std::{collections::BTreeSet, fs, io::Write, path::Path, process::Stdio};

fn run_rgit(
    root: &Path,
    args: &[&str],
    stdin: &[u8],
    extra_env: &[(&str, &str)],
) -> rgit_cli::RunOutput {
    let mut env = vec![
        ("GIT_CONFIG_NOSYSTEM".into(), Some("1".into())),
        (
            "GIT_CONFIG_GLOBAL".into(),
            Some(root.join("no-global-config").into_os_string()),
        ),
    ];
    for (k, v) in extra_env {
        env.push(((*k).into(), Some((*v).into())));
    }
    rgit_cli::run_in_process(rgit_cli::RunRequest {
        cwd: root.to_owned(),
        args: args.iter().map(Into::into).collect(),
        env,
        stdin: stdin.to_vec(),
    })
}

fn run_git_with_stdin(
    root: &Path,
    args: &[&str],
    stdin: &[u8],
    extra_env: &[(&str, &str)],
) -> Result<std::process::Output> {
    let mut cmd = git_command(root);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing stdin")?
        .write_all(stdin)?;
    Ok(child.wait_with_output()?)
}

/// PWR-1158 (`W14-F` `alternate-batch`): `cat-file --batch-check --unordered`
/// (stdin mode without `--batch-all-objects`) exits 0 and matches C Git
/// byte-for-byte, including across `objects/info/alternates` and
/// `GIT_ALTERNATE_OBJECT_DIRECTORIES`.
#[test]
fn cat_file_unordered_stdin_batch_matches_git_with_alternates() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let alt = tmp.path().join(format!("alt-{hash}.git"));
        let local = tmp.path().join(format!("local-{hash}.git"));
        for dir in [&alt, &local] {
            git(
                tmp.path(),
                &[
                    "init",
                    "-q",
                    "--bare",
                    "-b",
                    "main",
                    &format!("--object-format={hash}"),
                    dir.to_str().ok_or("utf8")?,
                ],
            )?;
        }

        let alt_stream = concat!(
            "blob\nmark :1\ndata 9\nalt-data\n\n",
            "commit refs/heads/main\ncommitter W14 <w14@example.test> 1700000000 +0000\ndata 4\nalt\nM 100644 :1 a.txt\n",
        );
        let alt_import = run_git_with_stdin(
            &alt,
            &["fast-import", "--quiet"],
            alt_stream.as_bytes(),
            &[],
        )?;
        assert!(alt_import.status.success(), "{alt_import:?}");
        git(&alt, &["repack", "-adq"])?;

        let local_stream = concat!(
            "blob\nmark :1\ndata 11\nlocal-data\n\n",
            "commit refs/heads/main\ncommitter W14 <w14@example.test> 1700000001 +0000\ndata 6\nlocal\nM 100644 :1 l.txt\n",
        );
        let loc_import = run_git_with_stdin(
            &local,
            &["fast-import", "--quiet"],
            local_stream.as_bytes(),
            &[],
        )?;
        assert!(loc_import.status.success(), "{loc_import:?}");

        let alt_commit = String::from_utf8(git(&alt, &["rev-parse", "main"])?.stdout)?;
        let alt_blob = String::from_utf8(git(&alt, &["rev-parse", "main:a.txt"])?.stdout)?;
        let loc_commit = String::from_utf8(git(&local, &["rev-parse", "main"])?.stdout)?;
        let missing = "0".repeat(if hash == "sha256" { 64 } else { 40 });
        let stdin = format!(
            "{}\n{}\n{}\n{}\n",
            loc_commit.trim(),
            alt_commit.trim(),
            alt_blob.trim(),
            missing
        );

        let alt_objs = alt.join("objects");
        let alt_objs_str = alt_objs.to_str().ok_or("utf8")?;

        // 1. Via GIT_ALTERNATE_OBJECT_DIRECTORIES
        for args in [
            &["cat-file", "--batch-check", "--unordered"][..],
            &[
                "cat-file",
                "--batch-check=%(objectname) %(objecttype)",
                "--unordered",
            ][..],
            &["cat-file", "--batch", "--unordered"][..],
        ] {
            let expected = run_git_with_stdin(
                &local,
                args,
                stdin.as_bytes(),
                &[("GIT_ALTERNATE_OBJECT_DIRECTORIES", alt_objs_str)],
            )?;
            assert!(expected.status.success(), "{hash} {args:?}: {expected:?}");
            let actual = run_rgit(
                &local,
                args,
                stdin.as_bytes(),
                &[("GIT_ALTERNATE_OBJECT_DIRECTORIES", alt_objs_str)],
            );
            assert_eq!(
                actual.status_code,
                0,
                "{hash} {args:?}: {}",
                String::from_utf8_lossy(&actual.stderr)
            );
            assert_eq!(actual.stdout, expected.stdout, "{hash} {args:?}");
        }

        // 2. Via objects/info/alternates + --batch-command --unordered + -t --unordered
        fs::write(
            local.join("objects/info/alternates"),
            format!("{alt_objs_str}\n"),
        )?;
        let args = ["cat-file", "--batch-check", "--unordered"];
        for n in [8, 16, 32] {
            let batch = stdin.repeat(n);
            let expected = run_git_with_stdin(&local, &args, batch.as_bytes(), &[])?;
            reset_hotpath_counters();
            let actual = run_rgit(&local, &args, batch.as_bytes(), &[]);
            let work = hotpath_counters();
            assert!(expected.status.success());
            assert_eq!(actual.status_code, 0);
            assert_eq!(actual.stdout, expected.stdout);
            assert!(
                (1..=4 * n).contains(&work.pack_headers),
                "{hash} n={n} {work:?}"
            );
            assert!(work.pack_catalog_opens <= 4, "{hash} n={n} {work:?}");
        }
        let cmd_stdin = format!("info {}\ncontents {}\n", alt_commit.trim(), alt_blob.trim());
        let expected_cmd = run_git_with_stdin(
            &local,
            &["cat-file", "--batch-command", "--unordered"],
            cmd_stdin.as_bytes(),
            &[],
        )?;
        assert!(expected_cmd.status.success());
        let actual_cmd = run_rgit(
            &local,
            &["cat-file", "--batch-command", "--unordered"],
            cmd_stdin.as_bytes(),
            &[],
        );
        assert_eq!(actual_cmd.status_code, 0);
        assert_eq!(actual_cmd.stdout, expected_cmd.stdout);

        let t_out = run_rgit(
            &local,
            &["cat-file", "-t", "--unordered", alt_commit.trim()],
            b"",
            &[],
        );
        assert_eq!(t_out.status_code, 0);
        assert_eq!(t_out.stdout, b"commit\n");
    }
    Ok(())
}

/// PWR-1150 (`W14-P6` `cat-sorted`): `cat-file --batch-all-objects --batch-check="%(objectname)"`
/// uses the `.idx`/MIDX-only fast path (0 pack reads) with exact C Git parity.
#[test]
fn cat_file_batch_all_objectname_fast_path_parity_and_zero_pack_reads() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        for n in 0..32 {
            fs::write(root.join(format!("f{}.txt", n % 5)), format!("rev {n}\n"))?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", &format!("c{n}")])?;
            if [7, 15, 31].contains(&n) {
                git(root, &["repack", "-adbq"])?;
                let args = [
                    "cat-file",
                    "--batch-all-objects",
                    "--batch-check=%(objectname)",
                ];
                let expected = git(root, &args)?;
                reset_odb_perf_counters();
                reset_hotpath_counters();
                let out = run_rgit(root, &args, b"", &[]);
                assert_eq!(out.status_code, 0);
                assert_eq!(out.stdout, expected.stdout);
                assert_eq!(odb_perf_counters().pack_file_reads, 0);
                assert_eq!(hotpath_counters().pack_record_reads, 0);
            }
        }
        fs::write(root.join("loose.txt"), "loose\n")?;
        git(root, &["add", "loose.txt"])?;

        for args in [
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objectname)",
            ][..],
            &[
                "cat-file",
                "--batch-all-objects",
                "-Z",
                "--batch-check=%(objectname)",
            ][..],
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=id:%(objectname)%(rest)!",
            ][..],
        ] {
            same(root, args)?;
            reset_odb_perf_counters();
            reset_hotpath_counters();
            let out = run_rgit(root, args, b"", &[]);
            assert_eq!(out.status_code, 0);
            assert_eq!(odb_perf_counters().pack_file_reads, 0, "{hash} {args:?}");
            assert_eq!(hotpath_counters().pack_record_reads, 0, "{hash} {args:?}");
            assert_eq!(hotpath_counters().pack_headers, 0, "{hash} {args:?}");
        }

        // Unordered `--batch-check=%(objectname)` also skips `.pack` reads and matches object set.
        let unord_args = [
            "cat-file",
            "--batch-all-objects",
            "--unordered",
            "--batch-check=%(objectname)",
        ];
        let expected = git(root, &unord_args)?.stdout;
        reset_odb_perf_counters();
        let actual = run_rgit(root, &unord_args, b"", &[]);
        assert_eq!(actual.status_code, 0);
        assert_eq!(odb_perf_counters().pack_file_reads, 0);
        let exp_set: BTreeSet<&[u8]> = expected.split(|&b| b == b'\n').collect();
        let act_set: BTreeSet<&[u8]> = actual.stdout.split(|&b| b == b'\n').collect();
        assert_eq!(act_set, exp_set, "{hash} unordered set mismatch");
    }
    Ok(())
}

/// PWR-1151 (`W14-P7` `packed-delete`): `rgit update-ref -d` on a repo with
/// over 1,000 packed refs deletes the target (and its peeled line if a tag)
/// cleanly, rejects mismatched old OIDs, and passes strict C Git fsck.
#[test]
fn update_ref_delete_on_large_packed_refs_cli_parity() -> Result {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path().join("packed.git");
    git(
        tmp.path(),
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            repo.to_str().ok_or("utf8")?,
        ],
    )?;
    let stream = concat!(
        "blob\nmark :1\ndata 4\none\n\n",
        "commit refs/heads/main\nmark :2\ncommitter W14 <w14@example.test> 1700000000 +0000\ndata 2\nc1\nM 100644 :1 f\n",
    );
    let imp = run_git_with_stdin(&repo, &["fast-import", "--quiet"], stream.as_bytes(), &[])?;
    assert!(imp.status.success());
    let head = String::from_utf8(git(&repo, &["rev-parse", "main"])?.stdout)?
        .trim()
        .to_owned();
    let mut create = String::new();
    for i in 0..1200 {
        create.push_str(&format!("create refs/heads/r{i:05} {head}\n"));
    }
    let upd = run_git_with_stdin(&repo, &["update-ref", "--stdin"], create.as_bytes(), &[])?;
    assert!(upd.status.success());
    git(&repo, &["pack-refs", "--all"])?;

    // Wrong expected OID must fail with exit code 1 and preserve the ref.
    let bad_oid = "1".repeat(40);
    let bad = run_rgit(
        &repo,
        &["update-ref", "-d", "refs/heads/r00600", &bad_oid],
        b"",
        &[],
    );
    assert_eq!(bad.status_code, 1);
    assert_eq!(
        String::from_utf8(git(&repo, &["rev-parse", "refs/heads/r00600"])?.stdout)?.trim(),
        head
    );

    #[cfg(debug_assertions)]
    {
        let original = fs::read_to_string(repo.join("packed-refs"))?;
        let staged = original.replace(&format!("{head} refs/heads/r00600\n"), "");
        assert_ne!(original, staged);
        let args = ["update-ref", "-d", "refs/heads/r00600", &head];
        let crash = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
            .current_dir(&repo)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", repo.join("empty-config"))
            .env("RGIT_FAILPOINT", "update-ref.prepared")
            .output()?;
        assert!(!crash.status.success());
        let lock = repo.join("packed-refs.lock");
        // The complete staged rewrite witnesses the cut before publication.
        assert_eq!(fs::read_to_string(&lock)?, staged);
        assert_eq!(fs::read_to_string(repo.join("packed-refs"))?, original);
        git(&repo, &["fsck", "--strict"])?;
        let retry = run_rgit(&repo, &args, b"", &[]);
        assert_ne!(retry.status_code, 0);
        assert_eq!(fs::read_to_string(&lock)?, staged);
        // Only the aborted child could have created locks in this fixture.
        fs::remove_file(lock)?;
        for name in [
            "HEAD.lock",
            "refs/heads/r00600.lock",
            "logs/refs/heads/r00600.lock",
        ] {
            let path = repo.join(name);
            if path.is_file() {
                fs::remove_file(path)?;
            }
        }
    }

    // Valid delete removes only refs/heads/r00600.
    let ok = run_rgit(&repo, &["update-ref", "-d", "refs/heads/r00600"], b"", &[]);
    assert_eq!(ok.status_code, 0, "{}", String::from_utf8_lossy(&ok.stderr));
    let gone = run_git_with_stdin(
        &repo,
        &["rev-parse", "--verify", "refs/heads/r00600"],
        b"",
        &[],
    )?;
    assert!(
        !gone.status.success(),
        "refs/heads/r00600 should be deleted"
    );
    assert_eq!(
        String::from_utf8(git(&repo, &["rev-parse", "refs/heads/r00599"])?.stdout)?.trim(),
        head
    );
    assert_eq!(
        String::from_utf8(git(&repo, &["rev-parse", "refs/heads/r00601"])?.stdout)?.trim(),
        head
    );
    git(&repo, &["fsck", "--strict"])?;
    Ok(())
}
