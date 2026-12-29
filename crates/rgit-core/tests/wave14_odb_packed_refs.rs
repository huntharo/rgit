//! Wave 14 Lane 4 (`PWR-1150`, `PWR-1151`):
//! - Index/MIDX-only OID enumeration (`Repository::scan_object_ids`) with zero
//!   `.pack` reads, alternates parity, corrupt index rejection, and scaling probe.
//! - Streaming zero-copy `packed-refs` delete/rewrite in `transact_refs` /
//!   `edit_single_ref` preserving peeled `^` tags, CAS, ADR-0003 fsync policy,
//!   failpoints, and sublinear/linear `n / 2n / 4n` work-count scaling.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use rgit_core::store::{
    hotpath_counters,
    odb::{odb_perf_counters, reset_odb_perf_counters},
    reset_hotpath_counters,
};
use rgit_core::write::{RefAction, RefCommand, RefEdit, RefExpectation, RefLog, Signature};
use rgit_core::{ObjectId, Repository, measure_fsync};

type TestResult = Result<(), Box<dyn std::error::Error>>;

// Git creates read-only indexes. Windows enforces that attribute on
// deletion as well as writes, so clear it only on our corruption fixtures.
fn allow_index_damage(path: &Path) -> std::io::Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        permissions.set_mode(permissions.mode() | 0o200);
    }
    #[cfg(windows)]
    #[allow(
        clippy::permissions_set_readonly_false,
        reason = "Windows read-only attribute"
    )]
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions)
}

fn git_cmd(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(key);
        }
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("empty-config"))
        .env("GIT_AUTHOR_NAME", "Wave14 Test")
        .env("GIT_AUTHOR_EMAIL", "w14@example.test")
        .env("GIT_COMMITTER_NAME", "Wave14 Test")
        .env("GIT_COMMITTER_EMAIL", "w14@example.test")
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

fn test_log(msg: &[u8]) -> RefLog {
    RefLog {
        committer: Signature {
            name: b"Wave14 Test".to_vec(),
            email: b"w14@example.test".to_vec(),
            seconds: 1_700_000_200,
            offset_minutes: 0,
        },
        message: msg.to_vec(),
    }
}

fn seed_commits_and_tags(
    repo: &Path,
) -> Result<(ObjectId, ObjectId, ObjectId), Box<dyn std::error::Error>> {
    let stream = concat!(
        "blob\nmark :1\ndata 4\none\n\n",
        "commit refs/heads/main\nmark :2\ncommitter Wave14 <w14@example.test> 1700000000 +0000\ndata 2\nc1\nM 100644 :1 f\n",
        "blob\nmark :3\ndata 4\ntwo\n\n",
        "commit refs/heads/main\nmark :4\ncommitter Wave14 <w14@example.test> 1700000001 +0000\ndata 2\nc2\nfrom :2\nM 100644 :3 f\n",
        "tag v_annotated\nfrom :4\ntagger Wave14 <w14@example.test> 1700000002 +0000\ndata 5\ntag1\n",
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
    let tag_oid = ObjectId::from_hex(
        run_git(repo, &["rev-parse", "refs/tags/v_annotated"])?
            .trim()
            .as_bytes(),
    )?;
    Ok((c1, c2, tag_oid))
}

/// PWR-1150 (`W14-P6`): `scan_object_ids` enumerates every object across loose,
/// single-pack, multi-pack, MIDX, extra post-MIDX pack, and alternates without
/// opening or reading any `.pack` file, and rejects corrupt `.idx` files.
#[test]
fn scan_object_ids_skips_packs_and_matches_git_across_layouts() -> TestResult {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let alt = tmp.path().join(format!("alt-{hash}.git"));
        let repo_dir = tmp.path().join(format!("repo-{hash}.git"));
        for dir in [&alt, &repo_dir] {
            run_git(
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

        // Seed alternate repo and pack it.
        let alt_stream = concat!(
            "blob\nmark :1\ndata 8\naltblob\n\n",
            "commit refs/heads/main\ncommitter W14 <w14@example.test> 1700000000 +0000\ndata 4\nalt\nM 100644 :1 a.txt\n",
        );
        run_git_stdin(&alt, &["fast-import", "--quiet"], alt_stream.as_bytes())?;
        run_git(&alt, &["repack", "-adq"])?;

        // Seed primary repo across two incremental packs + MIDX + third pack + loose object.
        for batch in 0..3 {
            let mut stream = String::new();
            for i in 0..30 {
                let n = batch * 30 + i;
                stream.push_str(&format!(
                    "commit refs/heads/main\ncommitter W14 <w14@example.test> {} +0000\ndata 4\nc{n:03}\n",
                    1_700_000_010 + n
                ));
                if batch != 0 && i == 0 {
                    stream.push_str("from refs/heads/main^0\n");
                }
                let body = format!("payload {hash} {n}\n");
                stream.push_str(&format!(
                    "M 100644 inline f{}\ndata {}\n{body}",
                    n % 7,
                    body.len()
                ));
            }
            stream.push_str("done\n");
            run_git_stdin(&repo_dir, &["fast-import", "--quiet"], stream.as_bytes())?;
            run_git(&repo_dir, &["repack", "-dq"])?;
            if batch == 1 {
                // MIDX covers the first two packs; batch 2 adds a third uncovered pack.
                run_git(&repo_dir, &["multi-pack-index", "write"])?;
            }
        }
        // Add one loose blob directly so loose + packed + MIDX coexist.
        let loose_id = run_git_stdin(&repo_dir, &["hash-object", "-w", "--stdin"], b"loose w14\n")?;

        let check_layout = |label: &str, env_alt: Option<&Path>| -> TestResult {
            let mut cmd = git_cmd(&repo_dir);
            if let Some(alt_objs) = env_alt {
                cmd.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", alt_objs);
            }
            let out = cmd
                .args([
                    "cat-file",
                    "--batch-all-objects",
                    "--batch-check=%(objectname)",
                ])
                .output()?;
            assert!(out.status.success(), "{label}: {out:?}");
            let expected: Vec<String> = String::from_utf8(out.stdout)?
                .lines()
                .map(str::to_owned)
                .collect();

            let mut repo = Repository::discover_scripting(&repo_dir)?;
            if let Some(alt_objs) = env_alt {
                repo = repo.with_read_alternates(&repo_dir, alt_objs.as_os_str())?;
            }

            for ordered in [true, false] {
                reset_odb_perf_counters();
                reset_hotpath_counters();
                let mut got = Vec::new();
                repo.scan_object_ids(ordered, &mut |id| {
                    got.push(id.to_string());
                    Ok(())
                })?;
                let odb = odb_perf_counters();
                let hp = hotpath_counters();
                assert_eq!(
                    odb.pack_file_reads, 0,
                    "{hash} {label} ordered={ordered}: {odb:?}"
                );
                assert_eq!(
                    odb.pack_window_fills, 0,
                    "{hash} {label} ordered={ordered}: {odb:?}"
                );
                assert_eq!(
                    odb.pack_window_bytes, 0,
                    "{hash} {label} ordered={ordered}: {odb:?}"
                );
                assert_eq!(
                    hp.pack_record_reads, 0,
                    "{hash} {label} ordered={ordered}: {hp:?}"
                );
                assert_eq!(
                    hp.pack_headers, 0,
                    "{hash} {label} ordered={ordered}: {hp:?}"
                );
                assert_eq!(
                    hp.object_reads, 0,
                    "{hash} {label} ordered={ordered}: {hp:?}"
                );
                assert_eq!(
                    hp.loose_header_probes, 0,
                    "{hash} {label} ordered={ordered}: {hp:?}"
                );
                if ordered {
                    assert_eq!(got, expected, "{hash} {label} sorted mismatch");
                } else {
                    assert_eq!(
                        got.first().map(String::as_str),
                        Some(loose_id.trim()),
                        "{label} loose first"
                    );
                    let unique: BTreeSet<_> = got.iter().cloned().collect();
                    assert_eq!(
                        unique.len(),
                        got.len(),
                        "{hash} {label} duplicate in unordered"
                    );
                    let mut sorted = got;
                    sorted.sort();
                    assert_eq!(sorted, expected, "{hash} {label} unordered set mismatch");
                }
            }
            Ok(())
        };

        check_layout("local-midx-plus-extra-pack-and-loose", None)?;
        check_layout("env-alternates", Some(&alt.join("objects")))?;

        fs::write(
            repo_dir.join("objects/info/alternates"),
            format!("{}\n", alt.join("objects").display()),
        )?;
        check_layout("file-alternates", None)?;
        fs::remove_file(repo_dir.join("objects/info/alternates"))?;

        // Fault each reader in isolation. Reopen after repair to exercise
        // recovery without reusing a catalog from a previous scan.
        let pack_dir = repo_dir.join("objects/pack");
        let midx_path = pack_dir.join("multi-pack-index");
        let original = fs::read(&midx_path)?;
        let mut damaged = original.clone();
        *damaged.last_mut().ok_or("empty MIDX")? ^= 1;
        allow_index_damage(&midx_path)?;
        fs::remove_file(&midx_path)?;
        for bytes in [&damaged[..], &original[..8]] {
            fs::write(&midx_path, bytes)?;
            let repo = Repository::discover_scripting(&repo_dir)?;
            assert!(repo.scan_object_ids(true, &mut |_| Ok(())).is_err());
        }
        fs::write(&midx_path, &original)?;
        check_layout("repaired-midx", None)?;

        // Corrupt an `.idx` file checksum -> ordered scan must fail closed.
        let idx_path = fs::read_dir(&pack_dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == "idx"))
            .ok_or("missing idx")?;
        // Remove MIDX so the `.idx` is read directly.
        fs::remove_file(&midx_path)?;
        if run_git(&repo_dir, &["multi-pack-index", "write", "--incremental"]).is_ok() {
            check_layout("incremental-midx", None)?;
            let layers = pack_dir.join("multi-pack-index.d");
            for entry in fs::read_dir(&layers)? {
                allow_index_damage(&entry?.path())?;
            }
            fs::remove_dir_all(layers)?;
        }
        let mut idx_bytes = fs::read(&idx_path)?;
        let last = idx_bytes.len() - 1;
        idx_bytes[last] ^= 0xff;
        allow_index_damage(&idx_path)?;
        fs::write(&idx_path, &idx_bytes)?;
        let repo = Repository::discover_scripting(&repo_dir)?;
        let err = repo.scan_object_ids(true, &mut |_| Ok(()));
        assert!(err.is_err(), "{hash}: corrupt .idx must be rejected");
        idx_bytes[last] ^= 0xff;
        fs::write(&idx_path, &idx_bytes)?;
        check_layout("repaired-idx", None)?;
    }
    Ok(())
}

/// PWR-1151 (`W14-P7`): Streaming `packed-refs` delete/rewrite preserves peeled
/// `^` tags, CAS (both rename-replace and in-place overwrite), abort, unsorted
/// files, fsync policy, and exhibits O(log N) read bytes on non-delete updates
/// and bounded linear read bytes (`<= 2.2x` file size) on single packed delete.
#[test]
fn streaming_packed_refs_delete_preserves_peels_cas_and_scaling() -> TestResult {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let repo_dir = tmp.path().join(format!("packed-{hash}.git"));
        run_git(
            tmp.path(),
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                &format!("--object-format={hash}"),
                repo_dir.to_str().ok_or("utf8")?,
            ],
        )?;
        let (c1, c2, tag_oid) = seed_commits_and_tags(&repo_dir)?;

        // Create 600 refs (>36 KiB sorted packed-refs) including peeled annotated tags.
        let mut create = String::new();
        for i in 0..500 {
            create.push_str(&format!("create refs/heads/r{i:05} {c2}\n"));
        }
        for i in 0..100 {
            create.push_str(&format!("create refs/tags/t{i:05} {tag_oid}\n"));
        }
        run_git_stdin(&repo_dir, &["update-ref", "--stdin"], create.as_bytes())?;
        run_git(&repo_dir, &["pack-refs", "--all"])?;

        let packed_path = repo_dir.join("packed-refs");
        let original = fs::read_to_string(&packed_path)?;
        assert!(original.starts_with("# pack-refs with:"));
        assert!(original.contains(&format!("{tag_oid} refs/tags/t00050\n^{c2}\n")));

        let repo = Repository::discover_scripting(&repo_dir)?;

        // 1. Delete one peeled annotated tag -> both the tag line and its `^` line vanish,
        //    while adjacent tags keep their peeled lines verbatim.
        repo.edit_single_ref(
            RefCommand::from(RefEdit {
                name: b"refs/tags/t00050".to_vec(),
                action: RefAction::Delete,
                expected: RefExpectation::MustEqual(tag_oid),
            }),
            &test_log(b"delete peeled tag"),
        )?;
        let after_tag_del = fs::read_to_string(&packed_path)?;
        assert!(!after_tag_del.contains("refs/tags/t00050"));
        assert!(after_tag_del.contains(&format!("{tag_oid} refs/tags/t00049\n^{c2}\n")));
        assert!(after_tag_del.contains(&format!("{tag_oid} refs/tags/t00051\n^{c2}\n")));
        run_git(&repo_dir, &["fsck", "--strict"])?;

        // 2. Delete first, middle, and last packed branch in one batch transaction.
        let batch = vec![
            RefCommand::from(RefEdit {
                name: b"refs/heads/r00000".to_vec(),
                action: RefAction::Delete,
                expected: RefExpectation::MustEqual(c2),
            }),
            RefCommand::from(RefEdit {
                name: b"refs/heads/r00250".to_vec(),
                action: RefAction::Delete,
                expected: RefExpectation::MustEqual(c2),
            }),
            RefCommand::from(RefEdit {
                name: b"refs/heads/r00499".to_vec(),
                action: RefAction::Delete,
                expected: RefExpectation::MustEqual(c2),
            }),
        ];
        assert!(repo.transact_refs(&batch, &test_log(b"multi delete"), || Ok(true))?);
        assert!(run_git(&repo_dir, &["rev-parse", "--verify", "refs/heads/r00000"]).is_err());
        assert!(run_git(&repo_dir, &["rev-parse", "--verify", "refs/heads/r00250"]).is_err());
        assert!(run_git(&repo_dir, &["rev-parse", "--verify", "refs/heads/r00499"]).is_err());
        assert_eq!(
            run_git(&repo_dir, &["rev-parse", "refs/heads/r00251"])?.trim(),
            c2.to_string()
        );
        run_git(&repo_dir, &["fsck", "--strict"])?;

        // 3. Abort in `decide()` leaves packed-refs byte-identical and drops lock.
        let before_abort = fs::read(&packed_path)?;
        assert!(!repo.transact_refs(
            &[RefCommand::from(RefEdit {
                name: b"refs/heads/r00100".to_vec(),
                action: RefAction::Delete,
                expected: RefExpectation::MustEqual(c2),
            })],
            &test_log(b"abort"),
            || Ok(false),
        )?);
        assert_eq!(fs::read(&packed_path)?, before_abort);
        assert!(!repo_dir.join("packed-refs.lock").exists());

        // 4. CAS conflict: rogue in-place same-length modification during `decide()` aborts.
        let tamper_path = packed_path.clone();
        let before_tamper = fs::read(&packed_path)?;
        let c1_hex = c1.to_string();
        let c2_hex = c2.to_string();
        let mut changed = None;
        let tampered_err = repo.transact_refs(
            &[RefCommand::from(RefEdit {
                name: b"refs/heads/r00101".to_vec(),
                action: RefAction::Delete,
                expected: RefExpectation::MustEqual(c2),
            })],
            &test_log(b"tamper"),
            || {
                let mut text = fs::read_to_string(&tamper_path)?;
                let needle = format!("{c2_hex} refs/heads/r00102\n");
                let replacement = format!("{c1_hex} refs/heads/r00102\n");
                assert_eq!(needle.len(), replacement.len());
                text = text.replacen(&needle, &replacement, 1);
                assert_ne!(text.as_bytes(), before_tamper);
                fs::write(&tamper_path, text.as_bytes())?;
                changed = Some(text);
                Ok(true)
            },
        );
        assert_eq!(
            fs::read_to_string(&packed_path)?,
            changed.ok_or("decide not reached")?
        );
        let err = tampered_err.err().ok_or("rogue edit must conflict")?;
        assert!(
            err.to_string()
                .contains("reference or lock changed: packed-refs"),
            "{hash}: {err}"
        );
        // A prepared non-delete must recheck the guarded value even if
        // the writer restores mtime and preserves the file length.
        fs::write(&packed_path, &before_tamper)?;
        let mtime = fs::metadata(&packed_path)?.modified()?;
        let mut decided = false;
        let err = repo
            .transact_refs(
                &[RefCommand::from(RefEdit {
                    name: b"refs/heads/r00102".to_vec(),
                    action: RefAction::Verify,
                    expected: RefExpectation::MustEqual(c2),
                })],
                &test_log(b"verify"),
                || {
                    let text = fs::read_to_string(&packed_path)?.replacen(
                        &format!("{c2_hex} refs/heads/r00102\n"),
                        &format!("{c1_hex} refs/heads/r00102\n"),
                        1,
                    );
                    fs::write(&packed_path, text)?;
                    fs::OpenOptions::new()
                        .write(true)
                        .open(&packed_path)?
                        .set_modified(mtime)?;
                    decided = true;
                    Ok(true)
                },
            )
            .err()
            .ok_or("stale verify")?;
        assert!(
            decided
                && err
                    .to_string()
                    .contains("reference or lock changed: packed-refs"),
            "{err}"
        );
        // Restore clean packed-refs and verify fsync policy under core.fsync=all.
        fs::write(&packed_path, &before_tamper)?;
        run_git(&repo_dir, &["config", "core.fsync", "all"])?;
        let repo_fsync = Repository::discover_scripting(&repo_dir)?;
        let (res, fsync_counts) = measure_fsync(|| {
            repo_fsync.edit_single_ref(
                RefCommand::from(RefEdit {
                    name: b"refs/heads/r00103".to_vec(),
                    action: RefAction::Delete,
                    expected: RefExpectation::MustEqual(c2),
                }),
                &test_log(b"fsync delete"),
            )
        });
        res?;
        assert!(fsync_counts.file_syncs > 0, "{hash}: {fsync_counts:?}");
        run_git(&repo_dir, &["fsck", "--strict"])?;
    }
    Ok(())
}

/// Deterministic `n / 2n / 4n` work-count scaling probe for `PWR-1151`:
/// - Non-delete update reads `O(log N)` bytes from sorted `packed-refs`.
/// - Single packed delete reads `<= 2.2 * file_len + 256 KiB` (streaming copy +
///   streaming CAS check, never 3-4x full-file materialization).
#[test]
fn packed_refs_n_2n_4n_work_count_scaling_probe() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let mut update_bytes = Vec::new();
    let mut delete_bytes = Vec::new();

    for n in [1000usize, 2000, 4000] {
        let repo_dir = tmp.path().join(format!("scale-{n}.git"));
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
        let (c1, c2, _) = seed_commits_and_tags(&repo_dir)?;
        let mut create = String::new();
        for i in 0..n {
            create.push_str(&format!("create refs/heads/r{i:06} {c2}\n"));
        }
        run_git_stdin(&repo_dir, &["update-ref", "--stdin"], create.as_bytes())?;
        run_git(&repo_dir, &["pack-refs", "--all"])?;
        let file_len = fs::metadata(repo_dir.join("packed-refs"))?.len() as usize;

        let repo = Repository::discover_scripting(&repo_dir)?;

        // Probe 1: Single non-delete update should use positional binary search (O(log N)).
        reset_hotpath_counters();
        repo.edit_single_ref(
            RefCommand::from(RefEdit {
                name: format!("refs/heads/r{:06}", n / 2).into_bytes(),
                action: RefAction::Set(c1),
                expected: RefExpectation::MustEqual(c2),
            }),
            &test_log(b"update"),
        )?;
        let upd_hp = hotpath_counters();
        assert!(upd_hp.packed_refs_bytes > 0);
        update_bytes.push((n, file_len, upd_hp.packed_refs_bytes));

        // Probe 2: Single packed delete streams without 3x-4x full-file re-reads.
        reset_hotpath_counters();
        repo.edit_single_ref(
            RefCommand::from(RefEdit {
                name: format!("refs/heads/r{:06}", n / 2 + 1).into_bytes(),
                action: RefAction::Delete,
                expected: RefExpectation::MustEqual(c2),
            }),
            &test_log(b"delete"),
        )?;
        let del_hp = hotpath_counters();
        assert!(del_hp.packed_refs_bytes >= file_len);
        delete_bytes.push((n, file_len, del_hp.packed_refs_bytes));

        assert!(
            del_hp.packed_refs_bytes <= file_len * 2 + 256 * 1024,
            "n={n} file_len={file_len} read={} (should be <= 2*file_len + 256 KiB)",
            del_hp.packed_refs_bytes
        );
        let dense: Vec<_> = (0..n / 10)
            .map(|i| {
                RefCommand::from(RefEdit {
                    name: format!("refs/heads/r{i:06}").into_bytes(),
                    action: RefAction::Delete,
                    expected: RefExpectation::MustEqual(c2),
                })
            })
            .collect();
        reset_hotpath_counters();
        assert!(repo.transact_refs(&dense, &test_log(b"dense"), || Ok(true))?);
        let bytes = hotpath_counters().packed_refs_bytes;
        assert!(
            (file_len..=3 * file_len).contains(&bytes),
            "dense n={n} bytes={bytes}"
        );
        let packed = repo_dir.join("packed-refs");
        let mut text = fs::read_to_string(&packed)?;
        text.push_str(&format!("{c2} refs/heads/a\n"));
        fs::write(&packed, &text)?;
        assert!(
            repo.edit_single_ref(
                RefCommand::from(RefEdit {
                    name: b"refs/heads/a".to_vec(),
                    action: RefAction::Set(c1),
                    expected: RefExpectation::MustNotExist,
                }),
                &test_log(b"disordered")
            )
            .is_err()
        );
        assert_eq!(fs::read_to_string(packed)?, text);
        assert!(!repo_dir.join("refs/heads/a").exists());
    }

    // At 4n, non-delete update reads far less than the full packed-refs file
    // (O(log N) positional probes instead of O(N) full-file scan).
    let (_, file_4n, upd_4n) = update_bytes[2];
    assert!(
        upd_4n < file_4n,
        "4n non-delete update should stay sublinear: {update_bytes:?}"
    );
    // Single delete scales linearly (not quadratically) from n to 4n.
    let (_, _, del_n) = delete_bytes[0];
    let (_, _, del_4n) = delete_bytes[2];
    assert!(
        del_4n <= del_n * 5,
        "4n packed delete bytes grew superlinearly: {delete_bytes:?}"
    );
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn packed_refs_delete_failpoint_recovery_leaves_file_intact() -> TestResult {
    let tmp = tempfile::tempdir()?;
    if std::env::var_os("RGIT_W14_FP_CHILD").is_some() {
        let repo_path = Path::new(&std::env::var("RGIT_W14_FP_REPO")?).to_path_buf();
        let c2 = ObjectId::from_hex(std::env::var("RGIT_W14_FP_C2")?.as_bytes())?;
        let repo = Repository::discover_scripting(&repo_path)?;
        let result = repo.edit_single_ref(
            RefCommand::from(RefEdit {
                name: b"refs/heads/r00250".to_vec(),
                action: RefAction::Delete,
                expected: RefExpectation::MustEqual(c2),
            }),
            &test_log(b"fp delete"),
        );
        let error = result.err().ok_or("prepare unexpectedly succeeded")?;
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

    let repo_dir = tmp.path().join("fp-packed-del.git");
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
    let (_, c2, _) = seed_commits_and_tags(&repo_dir)?;
    let mut create = String::new();
    for i in 0..500 {
        create.push_str(&format!("create refs/heads/r{i:05} {c2}\n"));
    }
    run_git_stdin(&repo_dir, &["update-ref", "--stdin"], create.as_bytes())?;
    run_git(&repo_dir, &["pack-refs", "--all"])?;

    let before = fs::read(repo_dir.join("packed-refs"))?;
    let child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "wave14_odb_packed_refs::packed_refs_delete_failpoint_recovery_leaves_file_intact",
        ])
        .env("RGIT_W14_FP_CHILD", "1")
        .env("RGIT_W14_FP_REPO", &repo_dir)
        .env("RGIT_W14_FP_C2", c2.to_string())
        .env("RGIT_FAILPOINT", "update-ref.prepared:error")
        .output()?;
    assert!(child.status.success(), "{child:?}");
    assert_eq!(fs::read(repo_dir.join("packed-refs"))?, before);
    assert!(!repo_dir.join("packed-refs.lock").exists());
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/r00250"])?.trim(),
        c2.to_string()
    );
    run_git(&repo_dir, &["fsck", "--strict"])?;
    Ok(())
}
