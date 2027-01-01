//! Wave 22 Lane 4 deterministic regression tests:
//! - Files-backend ref-lock contention & HEAD.lock scoping (dual-hash SHA-1/SHA-256)
//! - Early-stop `for-each-ref --count` work budgets & loose/packed byte-order parity
//! - Reftable `all_ref_tips` streaming decode & deduplication
//! - Compact `SelfContainedValidator` + bounded `checkout_fresh_clone` (including >4 MiB streaming)
//! - Failpoint recovery under `--features failpoints`

use crate::common::{Result, git, git_command};
use rgit_core::{
    BStr, ObjectId, Repository,
    ref_format::{Format, RefQuery, RefSource},
    reftable::take_record_visits,
    store::{hotpath_counters, reset_hotpath_counters},
    transport::{Options, clone},
    write::{RefAction, RefCommand, RefEdit, RefExpectation, RefLog, Signature},
};
use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::Path,
    process::Stdio,
    sync::{Arc, Barrier},
    thread,
};

fn file_url(path: &Path) -> Result<String> {
    let path = path
        .to_str()
        .ok_or("fixture path encoding")?
        .replace('\\', "/");
    let mut url = String::from("file://");
    if !path.starts_with('/') {
        url.push('/');
    }
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.:".contains(&byte) {
            url.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            write!(url, "%{byte:02X}")?;
        }
    }
    Ok(url)
}

fn rows_as_output(rows: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for row in rows {
        out.extend_from_slice(row);
        out.push(b'\n');
    }
    out
}

fn test_log(msg: &[u8]) -> RefLog {
    RefLog {
        committer: Signature {
            name: b"Wave22".to_vec(),
            email: b"wave22@example.invalid".to_vec(),
            seconds: 1_800_000_000,
            offset_minutes: 0,
        },
        message: msg.to_vec(),
    }
}

fn init_seeded_repo(root: &Path, hash: &str, backend: &str) -> Result<(ObjectId, ObjectId)> {
    let mut args = vec!["init", "-q", "-b", "main", "--object-format", hash];
    if backend == "reftable" {
        args.extend(["--ref-format", "reftable"]);
    }
    git(root, &args)?;
    git(root, &["config", "user.name", "Wave22"])?;
    git(root, &["config", "user.email", "wave22@example.invalid"])?;
    git(root, &["commit", "--allow-empty", "-qm", "c1"])?;
    git(root, &["commit", "--allow-empty", "-qm", "c2"])?;
    let repo = Repository::discover_history(root)?;
    let c1 = repo.resolve(BStr::new("HEAD~1"))?;
    let c2 = repo.resolve(BStr::new("HEAD"))?;
    Ok((c1, c2))
}

fn bulk_create_refs(root: &Path, lines: &str) -> Result {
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
fn files_unrelated_ref_updates_do_not_require_head_lock_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let (c1, c2) = init_seeded_repo(root, hash, "files")?;
        let mut create = String::new();
        for i in 0..400 {
            create.push_str(&format!("create refs/heads/r_{i:04} {c2}\n"));
        }
        bulk_create_refs(root, &create)?;
        git(root, &["pack-refs", "--all"])?;
        git(root, &["config", "core.filesRefLockTimeout", "0"])?;

        let head_lock = root.join(".git/HEAD.lock");
        let foreign = b"foreign-head-lock\n";
        fs::write(&head_lock, foreign)?;

        let repo = Repository::discover_scripting(root)?;

        // Unrelated ref create, update, and delete succeed even with HEAD.lock held.
        repo.edit_single_ref(
            RefCommand::from(RefEdit {
                name: b"refs/heads/unrelated".to_vec(),
                action: RefAction::Set(c1),
                expected: RefExpectation::MustNotExist,
            }),
            &test_log(b"create unrelated"),
        )?;
        assert_eq!(fs::read(&head_lock)?, foreign);
        repo.edit_single_ref(
            RefCommand::from(RefEdit {
                name: b"refs/heads/unrelated".to_vec(),
                action: RefAction::Set(c2),
                expected: RefExpectation::MustEqual(c1),
            }),
            &test_log(b"update unrelated"),
        )?;
        repo.edit_single_ref(
            RefCommand::from(RefEdit {
                name: b"refs/heads/unrelated".to_vec(),
                action: RefAction::Delete,
                expected: RefExpectation::MustEqual(c2),
            }),
            &test_log(b"delete unrelated"),
        )?;
        assert_eq!(fs::read(&head_lock)?, foreign);

        // Updating HEAD's symbolic target (refs/heads/main) MUST still wait on HEAD.lock
        // and fail with timeout=0 without disturbing the foreign lock.
        let main_err = repo.edit_single_ref(
            RefCommand::from(RefEdit {
                name: b"refs/heads/main".to_vec(),
                action: RefAction::Set(c1),
                expected: RefExpectation::MustEqual(c2),
            }),
            &test_log(b"update main"),
        );
        assert!(
            main_err.is_err(),
            "{hash}: updating HEAD target must honor HEAD.lock"
        );
        assert_eq!(fs::read(&head_lock)?, foreign);

        fs::remove_file(&head_lock)?;
        git(root, &["fsck", "--strict"])?;

        // A lying `# pack-refs with: sorted` header with an appended out-of-order ref
        // still detects the hidden ref and refuses MustNotExist.
        let packed = root.join(".git/packed-refs");
        let mut text = fs::read_to_string(&packed)?;
        text.push_str(&format!("{c2} refs/heads/aaa_disordered\n"));
        fs::write(&packed, &text)?;
        let disordered = repo.edit_single_ref(
            RefCommand::from(RefEdit {
                name: b"refs/heads/aaa_disordered".to_vec(),
                action: RefAction::Set(c1),
                expected: RefExpectation::MustNotExist,
            }),
            &test_log(b"disordered"),
        );
        assert!(
            disordered.is_err(),
            "{hash}: disordered sorted packed-refs must refuse MustNotExist"
        );
    }
    Ok(())
}

#[test]
fn files_multi_writer_cas_contention_stress_zero_failures() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let (_, c2) = init_seeded_repo(root, hash, "files")?;
        let mut create = String::new();
        for i in 0..1_000 {
            create.push_str(&format!("create refs/heads/b_{i:04} {c2}\n"));
        }
        bulk_create_refs(root, &create)?;
        git(root, &["pack-refs", "--all"])?;
        let mut starts = String::new();
        for i in 0..8 {
            starts.push_str(&format!("create refs/heads/bench-start-{i} {c2}\n"));
        }
        bulk_create_refs(root, &starts)?;

        let barrier = Arc::new(Barrier::new(8));
        let root_buf = root.to_path_buf();
        let mut handles = Vec::new();
        for i in 0..8usize {
            let barrier = Arc::clone(&barrier);
            let path = root_buf.clone();
            handles.push(thread::spawn(move || -> std::result::Result<(), String> {
                let repo = Repository::discover_scripting(&path).map_err(|e| e.to_string())?;
                let writer_ref = format!("refs/heads/bench-writer-{i}").into_bytes();
                let start_ref = format!("refs/heads/bench-start-{i}").into_bytes();
                barrier.wait();
                for step in 0..25 {
                    let edit = if step == 0 {
                        RefEdit {
                            name: start_ref.clone(),
                            action: RefAction::Delete,
                            expected: RefExpectation::MustEqual(c2),
                        }
                    } else if step % 2 == 1 {
                        RefEdit {
                            name: writer_ref.clone(),
                            action: RefAction::Set(c2),
                            expected: RefExpectation::MustNotExist,
                        }
                    } else {
                        RefEdit {
                            name: writer_ref.clone(),
                            action: RefAction::Delete,
                            expected: RefExpectation::MustEqual(c2),
                        }
                    };
                    repo.edit_single_ref(RefCommand::from(edit), &test_log(b"stress"))
                        .map_err(|e| format!("writer {i} step {step}: {e}"))?;
                }
                Ok(())
            }));
        }
        let mut failures = Vec::new();
        for handle in handles {
            if let Err(msg) = handle.join().map_err(|_| "writer panicked")? {
                failures.push(msg);
            }
        }
        assert!(
            failures.is_empty(),
            "{hash}: expected 0/200 contention failures, got {}: {:?}",
            failures.len(),
            &failures[..failures.len().min(3)]
        );
        assert!(!root.join(".git/HEAD.lock").exists());
        assert!(!root.join(".git/packed-refs.lock").exists());
        let listed = String::from_utf8(git(root, &["show-ref"])?.stdout)?;
        for i in 0..8 {
            assert!(
                !listed.contains(&format!("refs/heads/bench-start-{i}")),
                "{hash}: bench-start-{i} should be deleted"
            );
            assert!(
                !listed.contains(&format!("refs/heads/bench-writer-{i}")),
                "{hash}: bench-writer-{i} should end deleted (step 24 is even)"
            );
        }
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn for_each_ref_count_early_stop_files_and_reftable_work_budget() -> Result {
    for hash in ["sha1", "sha256"] {
        // 1. Heads-only packed-refs: tail-bound proves absence of `refs/replace/` in O(1),
        // so `--count=50` reads constant bytes (<= 16 KiB) as refs scale 4x (1k -> 4k).
        let mut heads_only_bytes = Vec::new();
        for n in [1_000usize, 4_000] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let (_, c2) = init_seeded_repo(root, hash, "files")?;
            let mut create = String::new();
            for i in 0..n {
                create.push_str(&format!("create refs/heads/b_{i:05} {c2}\n"));
            }
            bulk_create_refs(root, &create)?;
            git(root, &["pack-refs", "--all"])?;
            let packed_len = fs::metadata(root.join(".git/packed-refs"))?.len() as usize;

            let repo = Repository::discover_history(root)?;
            let default_fmt = Format::parse("%(objectname) %(objecttype)\t%(refname)")?;
            reset_hotpath_counters();
            let rows = repo.ref_rows(&RefQuery {
                source: RefSource::All,
                patterns: &[],
                include_root: false,
                exclude: &[],
                start_after: None,
                quote: None,
                merged: &[],
                no_merged: &[],
                contains: &[],
                no_contains: &[],
                points_at: &[],
                ignore_case: false,
                sort: &[],
                count: Some(50),
                format: &default_fmt,
                config_directory: None,
                config_overrides: &[],
            })?;
            let hp = hotpath_counters();
            let expected = git(root, &["for-each-ref", "--count=50"])?.stdout;
            assert_eq!(rows_as_output(&rows), expected, "{hash} heads-only n={n}");
            assert!(
                hp.packed_refs_bytes < packed_len / 2 && hp.packed_refs_bytes <= 16 * 1024,
                "{hash} heads-only n={n}: packed_refs_bytes={} packed_len={packed_len}",
                hp.packed_refs_bytes
            );
            heads_only_bytes.push(hp.packed_refs_bytes);
        }
        assert!(
            heads_only_bytes[1] <= heads_only_bytes[0].saturating_add(1024),
            "{hash}: heads-only packed_refs_bytes grew from {} to {}",
            heads_only_bytes[0],
            heads_only_bytes[1]
        );

        // 2. Mixed heads + tags (`refs/tags/*` > `refs/replace/`): O(log N) binary probe
        // stays sublinear as refs scale 4x, and prefix-bounded `--count=50 refs/tags/`
        // also stays bounded and matches Git.
        let mut mixed_bytes = Vec::new();
        let mut tag_prefix_bytes = Vec::new();
        for n in [1_000usize, 4_000] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let (_, c2) = init_seeded_repo(root, hash, "files")?;
            let mut create = String::new();
            for i in 0..n {
                create.push_str(&format!("create refs/heads/b_{i:05} {c2}\n"));
            }
            for i in 0..200 {
                create.push_str(&format!("create refs/tags/t_{i:05} {c2}\n"));
            }
            bulk_create_refs(root, &create)?;
            git(root, &["pack-refs", "--all"])?;
            let packed_len = fs::metadata(root.join(".git/packed-refs"))?.len() as usize;

            let repo = Repository::discover_history(root)?;
            let default_fmt = Format::parse("%(objectname) %(objecttype)\t%(refname)")?;

            reset_hotpath_counters();
            let rows = repo.ref_rows(&RefQuery {
                source: RefSource::All,
                patterns: &[],
                include_root: false,
                exclude: &[],
                start_after: None,
                quote: None,
                merged: &[],
                no_merged: &[],
                contains: &[],
                no_contains: &[],
                points_at: &[],
                ignore_case: false,
                sort: &[],
                count: Some(50),
                format: &default_fmt,
                config_directory: None,
                config_overrides: &[],
            })?;
            let hp = hotpath_counters();
            let expected = git(root, &["for-each-ref", "--count=50"])?.stdout;
            assert_eq!(rows_as_output(&rows), expected, "{hash} n={n}");
            assert!(
                hp.packed_refs_bytes < packed_len / 2 && hp.packed_refs_bytes <= 48 * 1024,
                "{hash} n={n}: packed_refs_bytes={} packed_len={packed_len}",
                hp.packed_refs_bytes
            );
            mixed_bytes.push(hp.packed_refs_bytes);

            reset_hotpath_counters();
            let prefix_pat = vec![b"refs/tags/".to_vec()];
            let tag_rows = repo.ref_rows(&RefQuery {
                source: RefSource::All,
                patterns: &prefix_pat,
                include_root: false,
                exclude: &[],
                start_after: None,
                quote: None,
                merged: &[],
                no_merged: &[],
                contains: &[],
                no_contains: &[],
                points_at: &[],
                ignore_case: false,
                sort: &[],
                count: Some(50),
                format: &default_fmt,
                config_directory: None,
                config_overrides: &[],
            })?;
            let hp_tags = hotpath_counters();
            let expected_tags = git(root, &["for-each-ref", "--count=50", "refs/tags/"])?.stdout;
            assert_eq!(
                rows_as_output(&tag_rows),
                expected_tags,
                "{hash} n={n} tags"
            );
            if n >= 4_000 {
                assert!(
                    hp_tags.packed_refs_bytes < packed_len / 3,
                    "{hash} n={n}: prefix packed_refs_bytes={} packed_len={packed_len}",
                    hp_tags.packed_refs_bytes
                );
            }
            tag_prefix_bytes.push(hp_tags.packed_refs_bytes);
        }
        // Logarithmic O(log N) growth when 4x-ing refs (+2 binary search steps).
        assert!(
            mixed_bytes[1] <= mixed_bytes[0].saturating_add(16 * 1024),
            "{hash}: mixed packed_refs_bytes grew from {} to {}",
            mixed_bytes[0],
            mixed_bytes[1]
        );
        assert!(
            tag_prefix_bytes[1] <= tag_prefix_bytes[0].saturating_add(24 * 1024),
            "{hash}: tag-prefix packed_refs_bytes grew from {} to {}",
            tag_prefix_bytes[0],
            tag_prefix_bytes[1]
        );

        // 3. Loose-only byte-order edge cases (`a-1` < `a/x` < `a0`) with --count early stop.
        let loose_dir = tempfile::tempdir()?;
        let loose_root = loose_dir.path();
        let (_, c2) = init_seeded_repo(loose_root, hash, "files")?;
        let mut create = String::new();
        create.push_str(&format!("create refs/heads/a-1 {c2}\n"));
        create.push_str(&format!("create refs/heads/a/x {c2}\n"));
        create.push_str(&format!("create refs/heads/a0 {c2}\n"));
        for i in 0..300 {
            create.push_str(&format!("create refs/heads/z_{i:04} {c2}\n"));
        }
        bulk_create_refs(loose_root, &create)?;
        let repo = Repository::discover_history(loose_root)?;
        let fmt = Format::parse("%(objectname) %(objecttype)\t%(refname)")?;
        let rows = repo.ref_rows(&RefQuery {
            source: RefSource::All,
            patterns: &[],
            include_root: false,
            exclude: &[],
            start_after: None,
            quote: None,
            merged: &[],
            no_merged: &[],
            contains: &[],
            no_contains: &[],
            points_at: &[],
            ignore_case: false,
            sort: &[],
            count: Some(25),
            format: &fmt,
            config_directory: None,
            config_overrides: &[],
        })?;
        let expected = git(loose_root, &["for-each-ref", "--count=25"])?.stdout;
        assert_eq!(rows_as_output(&rows), expected, "{hash} loose order");
    }
    Ok(())
}

#[test]
fn reftable_all_ref_tips_dedup_and_streaming_parity_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let (c1, c2) = init_seeded_repo(root, hash, "reftable")?;
        let mut create = String::new();
        for i in 0..1_500 {
            let oid = if i % 500 == 0 { c1 } else { c2 };
            create.push_str(&format!("create refs/heads/b_{i:04} {oid}\n"));
        }
        bulk_create_refs(root, &create)?;
        git(
            root,
            &["symbolic-ref", "refs/heads/sym_ok", "refs/heads/b_0000"],
        )?;
        git(
            root,
            &[
                "symbolic-ref",
                "refs/heads/sym_dangling",
                "refs/heads/does-not-exist",
            ],
        )?;
        git(root, &["pack-refs", "--all"])?;

        let repo = Repository::discover_history(root)?;
        take_record_visits();
        let tips = repo.all_ref_tips(true)?;
        let visits = take_record_visits();

        // Expected deduplicated OIDs from Git `show-ref --head`.
        let git_out = String::from_utf8(git(root, &["show-ref", "--head"])?.stdout)?;
        let expected_set: BTreeSet<String> = git_out
            .lines()
            .filter_map(|line| line.split_whitespace().next().map(str::to_owned))
            .collect();
        let actual_set: BTreeSet<String> = tips.iter().map(ToString::to_string).collect();
        assert_eq!(actual_set, expected_set, "{hash}: all_ref_tips set parity");
        assert_eq!(
            tips.len(),
            expected_set.len(),
            "{hash}: all_ref_tips must deduplicate OIDs"
        );
        // Single linear pass: visits should stay near the ~1503 records (not 2x).
        assert!(
            (1_500..=1_700).contains(&visits),
            "{hash}: unexpected reftable record visits={visits}"
        );
    }
    Ok(())
}

#[test]
fn fresh_clone_zero_copy_streaming_and_large_blob_parity_dual_hash() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        fs::create_dir(&src)?;
        git(&src, &["init", "-q", "-b", "main", "--object-format", hash])?;
        git(&src, &["config", "user.name", "Wave22"])?;
        git(&src, &["config", "user.email", "wave22@example.invalid"])?;

        // Build > 2048 files to exercise `checkout_fresh_clone` batching, plus a
        // >4.5 MiB blob to exercise oversized streaming without batch retention.
        let mut fi = git_command(&src)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .spawn()?;
        {
            let w = fi.stdin.as_mut().ok_or("stdin")?;
            writeln!(
                w,
                "commit refs/heads/main\nmark :1\nauthor Wave22 <w@e> 1800000000 +0000\ncommitter Wave22 <w@e> 1800000000 +0000\ndata 4\ninit"
            )?;
            for i in 0..2_100usize {
                let body = format!("blob content {i}\n");
                let mode = if i % 250 == 0 { "100755" } else { "100644" };
                writeln!(
                    w,
                    "M {mode} inline d{:02}/f{:04}.txt\ndata {}\n{body}",
                    i / 100,
                    i,
                    body.len()
                )?;
            }
            // Oversized >4.5 MiB blob (exceeds MAX_CACHED_BLOB = 4 MiB).
            let big = vec![b'Z'; 4_700_000];
            writeln!(w, "M 100644 inline large/big.bin\ndata {}", big.len())?;
            w.write_all(&big)?;
            writeln!(w)?;
        }
        assert!(fi.wait()?.success());
        git(&src, &["repack", "-ad", "-q"])?;

        let url = file_url(&src)?;
        clone(url.as_bytes(), &dst, false, true, &Options::default())?;

        assert_eq!(
            git(&dst, &["status", "--porcelain=v1"])?.stdout,
            b"",
            "{hash}: fresh clone worktree must be clean"
        );
        assert_eq!(
            fs::metadata(dst.join("large/big.bin"))?.len(),
            4_700_000,
            "{hash}: oversized streamed blob length"
        );
        assert_eq!(
            fs::read(dst.join("d00/f0000.txt"))?,
            b"blob content 0\n",
            "{hash}: first batch file"
        );
        assert_eq!(
            fs::read(dst.join("d20/f2099.txt"))?,
            b"blob content 2099\n",
            "{hash}: second batch file"
        );
        git(&dst, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(all(feature = "failpoints", debug_assertions))]
#[test]
fn files_ref_update_failpoint_leaves_no_head_lock_or_ref_change() -> Result {
    const CHILD_ROOT: &str = "RGIT_TEST_W22_FP_ROOT";
    const CHILD_OID: &str = "RGIT_TEST_W22_FP_OID";
    if let (Some(root), Some(oid)) = (std::env::var_os(CHILD_ROOT), std::env::var_os(CHILD_OID)) {
        let repo = Repository::discover_scripting(Path::new(&root))?;
        let oid = ObjectId::from_hex(oid.to_string_lossy().as_bytes())?;
        let res = repo.edit_single_ref(
            RefCommand::from(RefEdit {
                name: b"refs/heads/fp_unrelated".to_vec(),
                action: RefAction::Set(oid),
                expected: RefExpectation::MustNotExist,
            }),
            &test_log(b"fp"),
        );
        return match res {
            Ok(()) => Err("update-ref.prepared failpoint did not trigger".into()),
            Err(rgit_core::Error::Injected("update-ref.prepared")) => Ok(()),
            Err(other) => Err(format!("unexpected failpoint error: {other}").into()),
        };
    }

    // 1. Error-injected failpoint rolls back cleanly and leaves no locks; retry succeeds.
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let (c1, c2) = init_seeded_repo(root, "sha1", "files")?;
        git(root, &["pack-refs", "--all"])?;

        let child = std::process::Command::new(std::env::current_exe()?)
            .args([
                "wave22_refs_rss::files_ref_update_failpoint_leaves_no_head_lock_or_ref_change",
                "--exact",
            ])
            .current_dir(root)
            .env(CHILD_ROOT, root)
            .env(CHILD_OID, c1.to_string())
            .env("RGIT_FAILPOINT", "update-ref.prepared:error")
            .output()?;
        assert!(child.status.success(), "{child:?}");
        assert!(!root.join(".git/HEAD.lock").exists());
        assert!(!root.join(".git/packed-refs.lock").exists());
        assert!(!root.join(".git/refs/heads/fp_unrelated").exists());
        assert!(!root.join(".git/refs/heads/fp_unrelated.lock").exists());

        let repo = Repository::discover_scripting(root)?;
        repo.edit_single_ref(
            RefCommand::from(RefEdit {
                name: b"refs/heads/fp_unrelated".to_vec(),
                action: RefAction::Set(c2),
                expected: RefExpectation::MustNotExist,
            }),
            &test_log(b"retry"),
        )?;
        assert_eq!(
            String::from_utf8(git(root, &["rev-parse", "refs/heads/fp_unrelated"])?.stdout)?.trim(),
            c2.to_string()
        );
        git(root, &["fsck", "--strict"])?;
    }

    // 2. Hard-abort failpoint proves HEAD.lock was never created for an unrelated ref update,
    // while packed-refs.lock / target ref lock remain intact per ADR-0003.
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let (c1, _) = init_seeded_repo(root, "sha1", "files")?;
        git(root, &["pack-refs", "--all"])?;

        let child = std::process::Command::new(std::env::current_exe()?)
            .args([
                "wave22_refs_rss::files_ref_update_failpoint_leaves_no_head_lock_or_ref_change",
                "--exact",
            ])
            .current_dir(root)
            .env(CHILD_ROOT, root)
            .env(CHILD_OID, c1.to_string())
            .env("RGIT_FAILPOINT", "update-ref.prepared")
            .output()?;
        assert!(!child.status.success(), "{child:?}");
        assert!(!root.join(".git/HEAD.lock").exists());
        assert!(root.join(".git/packed-refs.lock").exists());
        assert!(root.join(".git/refs/heads/fp_unrelated.lock").exists());
        assert!(!root.join(".git/refs/heads/fp_unrelated").exists());
    }
    Ok(())
}

#[test]
fn for_each_ref_empty_candidates_with_commit_or_points_at_filters_dual_hash() -> Result {
    let format = Format::parse("%(refname) %(objectname)")?;
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let (c1, _) = init_seeded_repo(root, hash, backend)?;
            let c1_hex = c1.to_string();
            let repo = Repository::discover_scripting(root)?;

            let patterns = [b"refs/none".to_vec()];
            let c1_ref = BStr::new(c1_hex.as_bytes());
            let c1_slice: &[&BStr] = &[c1_ref];

            for (label, merged, no_merged, contains, no_contains, points_at) in [
                ("merged", c1_slice, &[][..], &[][..], &[][..], &[][..]),
                ("no-merged", &[][..], c1_slice, &[][..], &[][..], &[][..]),
                ("contains", &[][..], &[][..], c1_slice, &[][..], &[][..]),
                ("no-contains", &[][..], &[][..], &[][..], c1_slice, &[][..]),
                ("points-at", &[][..], &[][..], &[][..], &[][..], c1_slice),
            ] {
                let rows = repo.ref_rows(&RefQuery {
                    source: RefSource::All,
                    patterns: &patterns,
                    include_root: false,
                    exclude: &[],
                    start_after: None,
                    quote: None,
                    merged,
                    no_merged,
                    contains,
                    no_contains,
                    points_at,
                    ignore_case: false,
                    sort: &[],
                    count: None,
                    format: &format,
                    config_directory: None,
                    config_overrides: &[],
                })?;
                assert!(
                    rows.is_empty(),
                    "{hash}/{backend}/{label} expected empty rows"
                );
            }

            // Invalid filter revisions must still fail even when no ref matches the pattern.
            let missing_ref = BStr::new(b"refs/heads/does-not-exist");
            let missing: &[&BStr] = &[missing_ref];
            for (label, merged, points_at) in [
                ("bad-merged", missing, &[][..]),
                ("bad-points-at", &[][..], missing),
            ] {
                assert!(
                    repo.ref_rows(&RefQuery {
                        source: RefSource::All,
                        patterns: &patterns,
                        include_root: false,
                        exclude: &[],
                        start_after: None,
                        quote: None,
                        merged,
                        no_merged: &[],
                        contains: &[],
                        no_contains: &[],
                        points_at,
                        ignore_case: false,
                        sort: &[],
                        count: None,
                        format: &format,
                        config_directory: None,
                        config_overrides: &[],
                    })
                    .is_err(),
                    "{hash}/{backend}/{label} should reject unresolved filter target"
                );
            }
        }
    }
    Ok(())
}
