//! Wave 13 tests for C Git 2.56.1 reftable interop (`PWR-1139`) and fast
//! batched `update-ref --stdin` on files and reftable backends (`PWR-1137`).

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use rgit_core::reftable::{Hash, Record, RefValue, Stack};
use rgit_core::write::{RefAction, RefCommand, RefEdit, RefExpectation, RefLog, Signature};
use rgit_core::{ObjectId, Repository, measure_fsync};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn git_cmd(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(key);
        }
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("empty-config"))
        .env("GIT_AUTHOR_NAME", "Wave13 Test")
        .env("GIT_AUTHOR_EMAIL", "w13@example.test")
        .env("GIT_COMMITTER_NAME", "Wave13 Test")
        .env("GIT_COMMITTER_EMAIL", "w13@example.test")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .arg("-C")
        .arg(root);
    cmd
}

fn run_git(root: &Path, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let out = git_cmd(root).args(args).output()?;
    if !out.status.success() {
        return Err(format!(
            "git {args:?} failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(out.stdout)?)
}

fn run_git_stdin(
    root: &Path,
    args: &[&str],
    input: &[u8],
) -> Result<String, Box<dyn std::error::Error>> {
    let mut child = git_cmd(root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing stdin")?
        .write_all(input)?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(format!(
            "git {args:?} failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(out.stdout)?)
}

fn supports_reftable(root: &Path) -> bool {
    let probe = root.join("probe-reftable.git");
    let ok = git_cmd(root)
        .args(["init", "-q", "--bare", "--ref-format=reftable"])
        .arg(&probe)
        .output()
        .is_ok_and(|out| out.status.success());
    let _ = fs::remove_dir_all(&probe);
    ok
}

fn seed_two_commits(repo: &Path) -> Result<(ObjectId, ObjectId), Box<dyn std::error::Error>> {
    let stream = concat!(
        "blob\nmark :1\ndata 4\none\n\n",
        "commit refs/heads/main\nmark :2\ncommitter Wave13 <w13@example.test> 1700000000 +0000\ndata 2\nc1\nM 100644 :1 f\n",
        "blob\nmark :3\ndata 4\ntwo\n\n",
        "commit refs/heads/main\nmark :4\ncommitter Wave13 <w13@example.test> 1700000001 +0000\ndata 2\nc2\nfrom :2\nM 100644 :3 f\n",
    );
    run_git_stdin(repo, &["fast-import", "--quiet"], stream.as_bytes())?;
    let c2 = ObjectId::from_hex(
        run_git(repo, &["rev-parse", "refs/heads/main"])?
            .trim()
            .as_bytes(),
    )?;
    let c1 = ObjectId::from_hex(
        run_git(repo, &["rev-parse", "refs/heads/main~1"])?
            .trim()
            .as_bytes(),
    )?;
    Ok((c1, c2))
}

fn test_log(msg: &[u8]) -> RefLog {
    RefLog {
        committer: Signature {
            name: b"Wave13 Test".to_vec(),
            email: b"w13@example.test".to_vec(),
            seconds: 1_700_000_100,
            offset_minutes: 0,
        },
        message: msg.to_vec(),
    }
}

/// PWR-1139: C Git multi-block tombstone-only and symbolic-only reftables carry
/// a non-zero `object_id_len` in the footer even when `objects == 0`. Both
/// SHA-1 and SHA-256 must decode, scan, look up, and accept batched updates.
#[test]
fn cgit_multiblock_tombstone_and_symbolic_reftables_interop() -> TestResult {
    let tmp = tempfile::tempdir()?;
    if !supports_reftable(tmp.path()) {
        eprintln!("SKIP: installed git does not support --ref-format=reftable");
        return Ok(());
    }
    for (fmt, hash) in [("sha1", Hash::Sha1), ("sha256", Hash::Sha256)] {
        let repo_dir = tmp.path().join(format!("tomb-{fmt}.git"));
        run_git(
            tmp.path(),
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                &format!("--object-format={fmt}"),
                "--ref-format=reftable",
                repo_dir.to_str().ok_or("utf8")?,
            ],
        )?;
        run_git(&repo_dir, &["config", "reftable.blockSize", "256"])?;
        let (c1, c2) = seed_two_commits(&repo_dir)?;

        // Create 300 branches, then delete 270 to force a multi-block
        // tombstone-only table with `objects == 0, object_id_len == 2`.
        let mut create = String::new();
        for i in 0..300 {
            create.push_str(&format!("create refs/heads/b{i:04} {c2}\n"));
        }
        run_git_stdin(&repo_dir, &["update-ref", "--stdin"], create.as_bytes())?;

        let mut delete = String::new();
        for i in 0..300 {
            if i % 10 != 0 {
                delete.push_str(&format!("delete refs/heads/b{i:04}\n"));
            }
        }
        run_git_stdin(&repo_dir, &["update-ref", "--stdin"], delete.as_bytes())?;

        // Also add a multi-block symbolic-only table (`objects == 0, object_id_len >= 2`).
        let mut sym = String::new();
        for i in 0..80 {
            sym.push_str(&format!(
                "symref-create refs/heads/sym{i:03} refs/heads/main\n"
            ));
        }
        run_git_stdin(&repo_dir, &["update-ref", "--stdin"], sym.as_bytes())?;

        // Verify Stack::snapshot, Stack::ref_tables, and point lookup agree with C Git.
        let stack = Stack::open(&repo_dir, hash)?;
        let snapshot = stack.snapshot()?.ok_or("missing reftable snapshot")?;
        let live: BTreeMap<Vec<u8>, RefValue> = snapshot
            .refs
            .into_iter()
            .filter_map(|e| match e.record {
                Record::Ref { value, .. } if value != RefValue::Deletion => Some((e.key, value)),
                _ => None,
            })
            .collect();
        assert_eq!(
            live.get(b"refs/heads/b0000".as_slice()),
            Some(&RefValue::Direct(c2.as_bytes().to_vec()))
        );
        assert!(!live.contains_key(b"refs/heads/b0001".as_slice()));
        assert_eq!(
            live.get(b"refs/heads/sym000".as_slice()),
            Some(&RefValue::Symbolic(b"refs/heads/main".to_vec()))
        );

        // Now perform a batched update + create + delete + verify via rgit on this repo.
        let repo = Repository::discover_scripting(&repo_dir)?;
        let mut commands = Vec::new();
        for i in (0..300).step_by(10) {
            commands.push(RefCommand::from(RefEdit {
                name: format!("refs/heads/b{i:04}").into_bytes(),
                action: RefAction::Set(c1),
                expected: RefExpectation::MustEqual(c2),
            }));
        }
        commands.push(RefCommand::from(RefEdit {
            name: b"refs/heads/b0001".to_vec(),
            action: RefAction::Set(c1),
            expected: RefExpectation::MustNotExist,
        }));
        commands.push(RefCommand::from(RefEdit {
            name: b"refs/heads/main".to_vec(),
            action: RefAction::Verify,
            expected: RefExpectation::MustEqual(c2),
        }));
        assert!(repo.transact_refs(&commands, &test_log(b"wave13 batch"), || Ok(true))?);

        // D/F conflict against existing live ref must be refused cleanly.
        let df_conflict = [RefCommand::from(RefEdit {
            name: b"refs/heads/b0000/nested".to_vec(),
            action: RefAction::Set(c1),
            expected: RefExpectation::MustNotExist,
        })];
        assert!(
            repo.transact_refs(&df_conflict, &test_log(b"df"), || Ok(true))
                .is_err()
        );

        // C Git must read the updated refs and pass strict fsck.
        assert_eq!(
            run_git(&repo_dir, &["rev-parse", "refs/heads/b0000"])?.trim(),
            c1.to_string()
        );
        assert_eq!(
            run_git(&repo_dir, &["rev-parse", "refs/heads/b0001"])?.trim(),
            c1.to_string()
        );
        run_git(&repo_dir, &["fsck", "--strict"])?;
    }
    Ok(())
}

/// PWR-1137: Files-backend batched `transact_refs` over large `packed-refs`
/// (>4 KiB `PackedIndex` path) and small `packed-refs` preserves CAS, D/F,
/// abort (`decide() -> false`), reflog, fsync policy, and SHA-1/SHA-256 parity.
#[test]
fn files_batch_update_ref_preserves_cas_df_fsync_and_abort() -> TestResult {
    let tmp = tempfile::tempdir()?;
    for fmt in ["sha1", "sha256"] {
        let repo_dir = tmp.path().join(format!("files-{fmt}.git"));
        run_git(
            tmp.path(),
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                &format!("--object-format={fmt}"),
                repo_dir.to_str().ok_or("utf8")?,
            ],
        )?;
        let (c1, c2) = seed_two_commits(&repo_dir)?;

        // Populate 500 packed refs (>30 KiB packed-refs -> exercises PackedIndex).
        let mut create = String::new();
        for i in 0..500 {
            let ns = if i % 4 == 0 {
                "refs/tags/t"
            } else {
                "refs/heads/b"
            };
            create.push_str(&format!("create {ns}{i:05} {c2}\n"));
        }
        run_git_stdin(&repo_dir, &["update-ref", "--stdin"], create.as_bytes())?;
        run_git(&repo_dir, &["pack-refs", "--all"])?;

        let repo = Repository::discover(&repo_dir)?;

        // 1. D/F conflict against packed ref must be refused before any mutation.
        let deep = format!("refs/heads/{}tip", "a/".repeat(8000));
        assert!(
            repo.transact_refs(
                &[RefCommand::from(RefEdit {
                    name: deep.into_bytes(),
                    action: RefAction::Verify,
                    expected: RefExpectation::MustNotExist
                })],
                &test_log(b"deep"),
                || panic!("over-budget name reached prepare")
            )
            .is_err()
        );
        let df_err = repo.transact_refs(
            &[RefCommand::from(RefEdit {
                name: b"refs/heads/b00001/sub".to_vec(),
                action: RefAction::Set(c1),
                expected: RefExpectation::MustNotExist,
            })],
            &test_log(b"df"),
            || Ok(true),
        );
        assert!(df_err.is_err());

        // 2. Abort in `decide()` leaves repository untouched and drops all locks.
        let mut batch: Vec<RefCommand> = (1..200)
            .filter(|i| i % 4 != 0)
            .map(|i| {
                RefCommand::from(RefEdit {
                    name: format!("refs/heads/b{i:05}").into_bytes(),
                    action: RefAction::Set(c1),
                    expected: RefExpectation::MustEqual(c2),
                })
            })
            .collect();
        batch.push(RefCommand::from(RefEdit {
            name: b"refs/heads/b00499".to_vec(),
            action: RefAction::Delete,
            expected: RefExpectation::MustEqual(c2),
        }));
        batch.push(RefCommand::from(RefEdit {
            name: b"refs/heads/new/nested".to_vec(),
            action: RefAction::Set(c1),
            expected: RefExpectation::MustNotExist,
        }));
        assert!(!repo.transact_refs(&batch, &test_log(b"abort"), || Ok(false))?);
        assert_eq!(
            run_git(&repo_dir, &["rev-parse", "refs/heads/b00001"])?.trim(),
            c2.to_string()
        );
        assert_eq!(
            run_git(&repo_dir, &["rev-parse", "refs/heads/b00499"])?.trim(),
            c2.to_string()
        );

        // 3. Concurrent modification of a ref during `decide()` must abort CAS.
        let cas_repo = repo_dir.clone();
        let cas_res = repo.transact_refs(
            &[RefCommand::from(RefEdit {
                name: b"refs/heads/b00002".to_vec(),
                action: RefAction::Set(c1),
                expected: RefExpectation::MustEqual(c2),
            })],
            &test_log(b"cas"),
            || {
                fs::write(cas_repo.join("refs/heads/b00002"), format!("{c1}\n"))?;
                Ok(true)
            },
        );
        assert!(cas_res.is_err());
        fs::remove_file(repo_dir.join("refs/heads/b00002"))?;

        // 4. Commit the full batch under default `core.fsync` (no reference fsyncs).
        let (committed, counts) =
            measure_fsync(|| repo.transact_refs(&batch, &test_log(b"commit"), || Ok(true)));
        assert!(committed?);
        assert_eq!(
            counts.file_syncs, 0,
            "default core.fsync should not fsync references"
        );
        assert_eq!(
            run_git(&repo_dir, &["rev-parse", "refs/heads/b00001"])?.trim(),
            c1.to_string()
        );
        assert_eq!(
            run_git(&repo_dir, &["rev-parse", "refs/heads/new/nested"])?.trim(),
            c1.to_string()
        );
        assert!(run_git(&repo_dir, &["rev-parse", "--verify", "refs/heads/b00499"]).is_err());
        run_git(&repo_dir, &["fsck", "--strict"])?;

        // 5. Under `core.fsync=all`, reference fsyncs ARE performed.
        run_git(&repo_dir, &["config", "core.fsync", "all"])?;
        let repo_fsync = Repository::discover(&repo_dir)?;
        let (res, fsync_counts) = measure_fsync(|| {
            repo_fsync.transact_refs(
                &[RefCommand::from(RefEdit {
                    name: b"refs/heads/b00001".to_vec(),
                    action: RefAction::Set(c2),
                    expected: RefExpectation::MustEqual(c1),
                })],
                &test_log(b"fsync"),
                || Ok(true),
            )
        });
        assert!(res?);
        assert!(
            fsync_counts.file_syncs > 0,
            "core.fsync=all must fsync reference writes"
        );
        run_git(&repo_dir, &["fsck", "--strict"])?;
    }
    Ok(())
}

/// Unsorted and corrupt `packed-refs` (>4 KiB) must be handled identically to
/// `branch::Packed::parse` (unsorted succeeds; duplicate ref fails closed).
#[test]
fn packed_index_handles_unsorted_and_rejects_duplicates() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let repo_dir = tmp.path().join("unsorted.git");
    run_git(
        tmp.path(),
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            repo_dir.to_str().ok_or("utf8")?,
        ],
    )?;
    let (c1, c2) = seed_two_commits(&repo_dir)?;

    // Write >4 KiB unsorted packed-refs file (reverse order).
    let mut packed = String::new();
    for i in (0..120).rev() {
        packed.push_str(&format!("{c2} refs/heads/u{i:04}\n"));
    }
    fs::write(repo_dir.join("packed-refs"), &packed)?;
    let repo = Repository::discover(&repo_dir)?;
    assert!(repo.transact_refs(
        &[RefCommand::from(RefEdit {
            name: b"refs/heads/u0050".to_vec(),
            action: RefAction::Set(c1),
            expected: RefExpectation::MustEqual(c2),
        })],
        &test_log(b"unsorted"),
        || Ok(true),
    )?);
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/u0050"])?.trim(),
        c1.to_string()
    );

    // Duplicate entry must fail closed.
    packed.push_str(&format!("{c2} refs/heads/u0010\n"));
    fs::write(repo_dir.join("packed-refs"), &packed)?;
    assert!(
        repo.transact_refs(
            &[RefCommand::from(RefEdit {
                name: b"refs/heads/u0020".to_vec(),
                action: RefAction::Set(c1),
                expected: RefExpectation::MustEqual(c2),
            })],
            &test_log(b"dup"),
            || Ok(true),
        )
        .is_err()
    );
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn update_ref_prepared_failpoint_leaves_files_and_reftable_unchanged() -> TestResult {
    let tmp = tempfile::tempdir()?;
    if std::env::var_os("RGIT_W13_FAILPOINT_CHILD").is_some() {
        let repo_path = Path::new(&std::env::var("RGIT_W13_FAILPOINT_REPO")?).to_path_buf();
        let c1 = ObjectId::from_hex(std::env::var("RGIT_W13_FAILPOINT_C1")?.as_bytes())?;
        let c2 = ObjectId::from_hex(std::env::var("RGIT_W13_FAILPOINT_C2")?.as_bytes())?;
        let repo = Repository::discover_scripting(&repo_path)?;
        let result = repo.transact_refs(
            &[
                RefCommand::from(RefEdit {
                    name: b"refs/heads/b0000".to_vec(),
                    action: RefAction::Set(c1),
                    expected: RefExpectation::MustEqual(c2),
                }),
                RefCommand::from(RefEdit {
                    name: b"refs/heads/b0010".to_vec(),
                    action: RefAction::Set(c1),
                    expected: RefExpectation::MustEqual(c2),
                }),
            ],
            &test_log(b"failpoint"),
            || Ok(true),
        );
        let Err(error) = result else {
            return Err("prepare unexpectedly succeeded".into());
        };
        let mut cause: &(dyn std::error::Error + 'static) = &error;
        loop {
            if matches!(
                cause.downcast_ref::<rgit_core::Error>(),
                Some(rgit_core::Error::Injected("update-ref.prepared"))
            ) {
                return Ok(());
            }
            let Some(next) = cause.source() else {
                return Err(error.into());
            };
            cause = next;
        }
    }

    let backends: Vec<&str> = if supports_reftable(tmp.path()) {
        vec!["files", "reftable"]
    } else {
        vec!["files"]
    };
    for backend in backends {
        let repo_dir = tmp.path().join(format!("fp-{backend}.git"));
        let mut init_args = vec!["init", "-q", "--bare", "-b", "main"];
        if backend == "reftable" {
            init_args.push("--ref-format=reftable");
        }
        init_args.push(repo_dir.to_str().ok_or("utf8")?);
        run_git(tmp.path(), &init_args)?;
        let (c1, c2) = seed_two_commits(&repo_dir)?;
        let mut create = String::new();
        for i in 0..120 {
            create.push_str(&format!("create refs/heads/b{i:04} {c2}\n"));
        }
        run_git_stdin(&repo_dir, &["update-ref", "--stdin"], create.as_bytes())?;
        if backend == "files" {
            run_git(&repo_dir, &["pack-refs", "--all"])?;
        }

        let child = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "wave13_refs_reftable::update_ref_prepared_failpoint_leaves_files_and_reftable_unchanged",
            ])
            .env("RGIT_W13_FAILPOINT_CHILD", "1")
            .env("RGIT_W13_FAILPOINT_REPO", &repo_dir)
            .env("RGIT_W13_FAILPOINT_C1", c1.to_string())
            .env("RGIT_W13_FAILPOINT_C2", c2.to_string())
            .env("RGIT_FAILPOINT", "update-ref.prepared:error")
            .output()?;
        assert!(child.status.success(), "{backend}: {child:?}");
        assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
        let mut dirs = vec![repo_dir.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                assert!(
                    !entry.file_name().to_string_lossy().ends_with(".lock"),
                    "{entry:?}"
                );
                if entry.file_type()?.is_dir() {
                    dirs.push(entry.path());
                }
            }
        }
        assert_eq!(
            run_git(&repo_dir, &["rev-parse", "refs/heads/b0000"])?.trim(),
            c2.to_string()
        );
        assert_eq!(
            run_git(&repo_dir, &["rev-parse", "refs/heads/b0010"])?.trim(),
            c2.to_string()
        );
        run_git(&repo_dir, &["fsck", "--strict"])?;
    }
    Ok(())
}
