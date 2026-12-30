//! Wave 16 Lane 3 (PWR-1187, PWR-1189, PWR-1184, PWR-1190, PWR-1191, PWR-1193, PWR-1186):
//! Core parity, failpoint recovery, and deterministic `n / 2n / 4n` scaling tests for:
//! - W16-A (PWR-1187): `checkout HEAD` / `checkout <branch>` after `clone --no-checkout` +
//!   `sparse-checkout set` (both non-cone and cone + `--sparse-index`).
//! - W16-C (PWR-1189): non-cone `sparse-checkout set` with 300 mixed patterns without
//!   hitting a read-limit cliff, with linear `n / 2n / 4n` scaling and C Git parity.
//! - W16-P4 (PWR-1184): `sparse-checkout set` with `--sparse-index` preserves untouched
//!   sparse directory entries in `O(1)` relative to total repo directories.
//! - W16-E (PWR-1190): `add --sparse` stages outside-cone files and preserves sparse-index;
//!   `add` without `--sparse` refuses with `AddRefusal::SkipWorktree`.
//! - W16-F (PWR-1191): `mv`, `cherry-pick`, and `restore` support `--sparse-index` and
//!   preserve untouched sparse directory entries.
//! - W16-H (PWR-1193): `rebase` succeeds inside shallow repositories above the shallow cut
//!   and refuses ranges crossing the shallow boundary without mutating state.
//! - W16-P6/P7/P8 (PWR-1186): distant `checkout`/`checkout -f` scaling, 2k-rename
//!   `merge-tree` default `renameLimit` & scaling, and `status` directory-range narrowing.

use crate::common::{Result, fsck, git, git_command};
use rgit_core::diff_plumbing::measure_worktree_io;
use rgit_core::store::{hotpath_counters, reset_hotpath_counters};
use rgit_core::write::{
    AddOptions, AddRefusal, CommitRequest, HistoryKind, HistoryOutcome, LocalRepository, Signature,
    SparseAction, SparseOptions, SwitchTarget,
};
use rgit_core::{BStr, Repository, UntrackedMode};
use std::fs;
use std::path::Path;

fn identity() -> Signature {
    Signature {
        name: b"Test".to_vec(),
        email: b"test@example.invalid".to_vec(),
        seconds: 1_767_225_600,
        offset_minutes: 0,
    }
}

fn commit_request() -> CommitRequest {
    CommitRequest {
        message: Vec::new(),
        author: identity(),
        committer: identity(),
        allow_empty: false,
    }
}

fn path_str(p: &Path) -> Result<&str> {
    p.to_str().ok_or_else(|| "non-utf8 path".into())
}

fn write_and_commit(root: &Path, message: &str) -> Result {
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", message])?;
    Ok(())
}

#[test]
fn w16_a_no_checkout_sparse_checkout_cone_and_non_cone() -> Result {
    let temp = tempfile::tempdir()?;
    let origin = temp.path().join("origin");
    fs::create_dir(&origin)?;
    git(&origin, &["init", "-qb", "main"])?;
    fs::write(origin.join("README.md"), b"root readme\n")?;
    for (dir, file, body) in [
        (
            "kernel/sched",
            "core.c",
            "int sched_core(void) { return 1; }\n",
        ),
        (
            "kernel/sched",
            "fair.c",
            "int sched_fair(void) { return 2; }\n",
        ),
        ("drivers/net", "eth.c", "int eth(void) { return 3; }\n"),
        ("fs/ext4", "inode.c", "int ext4(void) { return 4; }\n"),
    ] {
        fs::create_dir_all(origin.join(dir))?;
        fs::write(origin.join(dir).join(file), body)?;
    }
    write_and_commit(&origin, "initial")?;

    // Repro 1: clone --no-checkout -> sparse-checkout set --no-cone -> checkout main
    let non_cone = temp.path().join("non-cone");
    git(
        temp.path(),
        &[
            "clone",
            "-q",
            "--no-checkout",
            path_str(&origin)?,
            path_str(&non_cone)?,
        ],
    )?;
    let repo = Repository::discover(&non_cone)?;
    let rules = vec![b"/README.md".to_vec(), b"/kernel/sched/*".to_vec()];
    repo.sparse_checkout_with_options(
        SparseAction::Set(Some(false), &rules),
        SparseOptions::default(),
    )?;
    assert!(
        !non_cone.join(".git/index").exists(),
        "sparse-checkout set before first checkout should leave index absent like C Git"
    );
    let local = LocalRepository::discover(&non_cone)?;
    local.checkout(SwitchTarget::Existing(b"main"), false)?;
    assert!(non_cone.join("README.md").exists());
    assert!(non_cone.join("kernel/sched/core.c").exists());
    assert!(non_cone.join("kernel/sched/fair.c").exists());
    assert!(!non_cone.join("drivers").exists());
    assert!(!non_cone.join("fs").exists());
    let status = git(&non_cone, &["status", "--porcelain=v2"])?;
    assert!(
        status.stdout.is_empty(),
        "expected clean status after non-cone checkout, got: {}",
        String::from_utf8_lossy(&status.stdout)
    );
    fsck(&non_cone)?;

    // Repro 2: clone --no-checkout -> sparse-checkout init --cone --sparse-index -> set -> checkout HEAD
    let cone = temp.path().join("cone");
    git(
        temp.path(),
        &[
            "clone",
            "-q",
            "--no-checkout",
            path_str(&origin)?,
            path_str(&cone)?,
        ],
    )?;
    let repo = Repository::discover(&cone)?;
    repo.sparse_checkout_with_options(
        SparseAction::Init(Some(true)),
        SparseOptions {
            sparse_index: Some(true),
            skip_checks: false,
        },
    )?;
    repo.sparse_checkout_with_options(
        SparseAction::Set(Some(true), &[b"kernel/sched".to_vec()]),
        SparseOptions {
            sparse_index: Some(true),
            skip_checks: false,
        },
    )?;
    git(&cone, &["config", "core.fsync", "all"])?;
    let local = LocalRepository::discover(&cone)?;
    let (result, syncs) =
        rgit_core::measure_fsync(|| local.checkout(SwitchTarget::Existing(b"HEAD"), false));
    result?;
    // Loose commit plus root, kernel, sched and both collapsed tree roots.
    #[cfg(unix)]
    assert!(
        syncs.file_syncs_for(rgit_core::FsyncComponent::LooseObject) >= 6,
        "{syncs:?}"
    );
    #[cfg(not(unix))]
    let _ = syncs;
    assert!(cone.join("README.md").exists());
    assert!(cone.join("kernel/sched/core.c").exists());
    assert!(cone.join("kernel/sched/fair.c").exists());
    assert!(!cone.join("drivers").exists());
    assert!(!cone.join("fs").exists());
    let status = git(&cone, &["status", "--porcelain=v2"])?;
    assert!(
        status.stdout.is_empty(),
        "expected clean status after cone sparse-index checkout HEAD, got: {}",
        String::from_utf8_lossy(&status.stdout)
    );
    let ls = String::from_utf8(git(&cone, &["ls-files", "-v", "--sparse"])?.stdout)?;
    assert!(ls.contains("H kernel/sched/core.c"), "ls-files:\n{ls}");
    assert!(
        ls.contains("S drivers/"),
        "expected sparse dir S drivers/:\n{ls}"
    );
    assert!(ls.contains("S fs/"), "expected sparse dir S fs/:\n{ls}");
    fsck(&cone)?;
    Ok(())
}

#[test]
fn w16_c_non_cone_300_patterns_scaling_n_2n_4n() -> Result {
    let mut patterns = Vec::with_capacity(300);
    patterns.push(b"/root.txt".to_vec());
    for i in 0..100 {
        patterns.push(format!("/d{i:03}/keep*.rs").into_bytes());
    }
    for i in 100..200 {
        patterns.push(format!("/d{i:03}/**").into_bytes());
    }
    for i in 200..250 {
        patterns.push(format!("*.ext{i}").into_bytes());
    }
    for i in 0..49 {
        patterns.push(format!("!/d{i:03}/keep0.rs").into_bytes());
    }
    assert_eq!(patterns.len(), 300);

    let mut io_counts = Vec::new();
    for &dirs in &[20usize, 40, 80] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        git(root, &["init", "-qb", "main"])?;
        fs::write(root.join("root.txt"), b"root\n")?;
        for d in 0..dirs {
            let sub = root.join(format!("d{d:03}"));
            fs::create_dir_all(&sub)?;
            for f in 0..5 {
                let name = if f < 2 {
                    format!("keep{f}.rs")
                } else {
                    format!("other{f}.txt")
                };
                fs::write(sub.join(name), format!("d={d} f={f}\n"))?;
            }
        }
        write_and_commit(root, "seed")?;

        // Compare exact parity against C Git on the smallest fixture.
        if dirs == 20 {
            let cgit_dir = temp.path().join("cgit_copy");
            git(
                temp.path(),
                &["clone", "-q", path_str(root)?, path_str(&cgit_dir)?],
            )?;
            let mut stdin_bytes = Vec::new();
            for p in &patterns {
                stdin_bytes.extend_from_slice(p);
                stdin_bytes.push(b'\n');
            }
            let mut child = git_command(&cgit_dir)
                .args(["sparse-checkout", "set", "--no-cone", "--stdin"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()?;
            let stdin = child.stdin.as_mut().ok_or("missing stdin")?;
            std::io::Write::write_all(stdin, &stdin_bytes)?;
            let out = child.wait_with_output()?;
            assert!(out.status.success(), "cgit failed: {out:?}");

            let repo = Repository::discover(root)?;
            let (res, io) = measure_worktree_io(|| {
                repo.sparse_checkout_with_options(
                    SparseAction::Set(Some(false), &patterns),
                    SparseOptions::default(),
                )
            });
            res?;
            io_counts.push(io.lstats + io.file_opens + io.dir_opens);

            let cgit_ls = git(&cgit_dir, &["ls-files", "-v"])?.stdout;
            let rgit_ls = git(root, &["ls-files", "-v"])?.stdout;
            assert_eq!(
                String::from_utf8_lossy(&rgit_ls),
                String::from_utf8_lossy(&cgit_ls),
                "non-cone 300-pattern parity mismatch against C Git"
            );
        } else {
            let repo = Repository::discover(root)?;
            let (res, io) = measure_worktree_io(|| {
                repo.sparse_checkout_with_options(
                    SparseAction::Set(Some(false), &patterns),
                    SparseOptions::default(),
                )
            });
            res?;
            io_counts.push(io.lstats + io.file_opens + io.dir_opens);
        }
    }
    assert!(
        io_counts[2] <= io_counts[0] * 6 + 64,
        "non-cone 300-pattern I/O must scale linearly across n/2n/4n: {io_counts:?}"
    );
    Ok(())
}

#[test]
fn w16_p4_sparse_index_set_preserves_untouched_sparse_dirs_scaling() -> Result {
    let mut object_reads = Vec::new();
    for &dirs in &[20usize, 40, 80] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        git(root, &["init", "-qb", "main"])?;
        fs::write(root.join("top.txt"), b"top\n")?;
        for d in 0..dirs {
            let sub = root.join(format!("pkg{d:03}"));
            fs::create_dir_all(&sub)?;
            for f in 0..6 {
                fs::write(sub.join(format!("f{f}.txt")), format!("pkg{d}-{f}\n"))?;
            }
        }
        write_and_commit(root, "tree")?;

        let repo = Repository::discover(root)?;
        repo.sparse_checkout_with_options(
            SparseAction::Init(Some(true)),
            SparseOptions {
                sparse_index: Some(true),
                skip_checks: false,
            },
        )?;
        repo.sparse_checkout_with_options(
            SparseAction::Set(Some(true), &[b"pkg000".to_vec()]),
            SparseOptions {
                sparse_index: Some(true),
                skip_checks: false,
            },
        )?;

        // Now switch from pkg000 to pkg001: untouched pkg002..pkg{dirs-1} must
        // stay collapsed as sparse dir entries without expanding their trees.
        reset_hotpath_counters();
        repo.sparse_checkout_with_options(
            SparseAction::Set(Some(true), &[b"pkg001".to_vec()]),
            SparseOptions {
                sparse_index: Some(true),
                skip_checks: false,
            },
        )?;
        let c = hotpath_counters();
        object_reads.push(c.object_reads + c.tree_hashes);

        assert!(!root.join("pkg000").exists());
        assert!(root.join("pkg001/f0.txt").exists());
        let ls = String::from_utf8(git(root, &["ls-files", "-v", "--sparse"])?.stdout)?;
        assert!(
            ls.contains("S pkg000/"),
            "pkg000 should collapse to S:\n{ls}"
        );
        assert!(
            ls.contains("S pkg002/"),
            "untouched pkg002 should remain S:\n{ls}"
        );
        assert!(
            ls.contains("H pkg001/f0.txt"),
            "pkg001 should materialize:\n{ls}"
        );
        fsck(root)?;
    }
    // Object reads and tree hashes when switching 1 cone dir must NOT grow linearly with total repo dirs.
    assert!(
        object_reads[2] <= object_reads[0] + 4,
        "sparse-index set expanded untouched sparse dirs across n/2n/4n: object_reads={object_reads:?}"
    );
    Ok(())
}

#[test]
fn w16_e_add_sparse_and_skip_worktree_refusal() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-qb", "main"])?;
    fs::create_dir_all(root.join("in"))?;
    fs::create_dir_all(root.join("out"))?;
    fs::write(root.join("in/a.txt"), b"in\n")?;
    fs::write(root.join("out/b.txt"), b"out-v1\n")?;
    write_and_commit(root, "base")?;

    let repo = Repository::discover(root)?;
    repo.sparse_checkout_with_options(
        SparseAction::Init(Some(true)),
        SparseOptions {
            sparse_index: Some(true),
            skip_checks: false,
        },
    )?;
    repo.sparse_checkout_with_options(
        SparseAction::Set(Some(true), &[b"in".to_vec()]),
        SparseOptions {
            sparse_index: Some(true),
            skip_checks: false,
        },
    )?;

    fs::create_dir_all(root.join("out"))?;
    fs::write(root.join("out/b.txt"), b"out-v2\n")?;

    let Err(err) = repo.add_with_options(&[BStr::new(b"out/b.txt")], AddOptions::default()) else {
        return Err("add outside sparse cone without --sparse must refuse".into());
    };
    let refused = match &err {
        rgit_core::Error::Other(cause) => cause.downcast_ref::<AddRefusal>(),
        _ => None,
    };
    assert!(
        matches!(refused, Some(AddRefusal::SkipWorktree(p)) if p == b"out/b.txt"),
        "expected AddRefusal::SkipWorktree, got {err:?}"
    );

    repo.add_with_options(
        &[BStr::new(b"out/b.txt")],
        AddOptions {
            sparse: true,
            ..Default::default()
        },
    )?;
    let diff = String::from_utf8(git(root, &["diff", "--cached", "--name-only"])?.stdout)?;
    assert_eq!(diff.trim(), "out/b.txt");
    fsck(root)?;
    Ok(())
}

#[test]
fn w16_f_mv_cherry_pick_restore_support_sparse_index() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-qb", "main"])?;
    fs::create_dir_all(root.join("a"))?;
    fs::create_dir_all(root.join("b"))?;
    fs::write(root.join("a/one.txt"), b"one\n")?;
    fs::write(root.join("b/outside.txt"), b"outside\n")?;
    write_and_commit(root, "base")?;

    git(root, &["checkout", "-qb", "topic"])?;
    fs::write(root.join("a/pick.txt"), b"picked\n")?;
    write_and_commit(root, "topic commit")?;
    let pick_oid = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?
        .trim()
        .to_string();

    git(root, &["checkout", "-q", "main"])?;
    let repo = Repository::discover(root)?;
    repo.sparse_checkout_with_options(
        SparseAction::Init(Some(true)),
        SparseOptions {
            sparse_index: Some(true),
            skip_checks: false,
        },
    )?;
    repo.sparse_checkout_with_options(
        SparseAction::Set(Some(true), &[b"a".to_vec()]),
        SparseOptions {
            sparse_index: Some(true),
            skip_checks: false,
        },
    )?;
    // Re-discover after sparse-checkout updates `.git/config` with `index.sparse=true`.
    let local = LocalRepository::discover(root)?;
    let repo = Repository::discover(root)?;

    let before = fs::read(root.join(".git/index"))?;
    fs::create_dir_all(root.join("b"))?;
    assert!(local.move_path(b"a/one.txt", b"b/one.txt", false).is_err());
    assert_eq!(fs::read(root.join(".git/index"))?, before);
    assert!(!root.join("b/one.txt").exists());
    fs::write(root.join("a/one.txt"), b"dirty\n")?;
    for paths in [vec!["b/outside.txt"], vec!["a/one.txt", "b/outside.txt"]] {
        let oracle = git_command(root).arg("restore").args(&paths).output()?;
        assert!(!oracle.status.success(), "{oracle:?}");
        let specs = paths
            .iter()
            .map(|path| path.as_bytes().to_vec())
            .collect::<Vec<_>>();
        assert!(local.restore(&specs, false, true, None).is_err());
        assert_eq!(fs::read(root.join("a/one.txt"))?, b"dirty\n");
        assert!(!root.join("b/outside.txt").exists());
    }
    fs::write(root.join("a/one.txt"), b"one\n")?;

    // 1. mv inside cone preserves sparse directory S b/
    local.move_path(b"a/one.txt", b"a/two.txt", false)?;
    assert!(!root.join("a/one.txt").exists());
    assert_eq!(fs::read(root.join("a/two.txt"))?, b"one\n");
    let ls = String::from_utf8(git(root, &["ls-files", "-v", "--sparse"])?.stdout)?;
    assert!(ls.contains("S b/"), "mv lost sparse dir entry:\n{ls}");

    // 2. restore --staged + worktree preserves sparse directory S b/
    local.restore(
        &[b"a/one.txt".to_vec(), b"a/two.txt".to_vec()],
        true,
        false,
        Some(b"HEAD"),
    )?;
    fs::remove_file(root.join("a/two.txt"))?;
    local.restore(&[b"a/one.txt".to_vec()], false, true, None)?;
    assert_eq!(fs::read(root.join("a/one.txt"))?, b"one\n");
    let ls = String::from_utf8(git(root, &["ls-files", "-v", "--sparse"])?.stdout)?;
    assert!(ls.contains("S b/"), "restore lost sparse dir entry:\n{ls}");

    // 3. cherry-pick succeeds and preserves sparse directory S b/
    let outcome = repo.replay(
        HistoryKind::CherryPick,
        &[pick_oid.as_bytes()],
        &commit_request(),
    )?;
    assert!(matches!(outcome, HistoryOutcome::Complete));
    assert_eq!(fs::read(root.join("a/pick.txt"))?, b"picked\n");
    let ls = String::from_utf8(git(root, &["ls-files", "-v", "--sparse"])?.stdout)?;
    assert!(
        ls.contains("S b/"),
        "cherry-pick lost sparse dir entry:\n{ls}"
    );
    fsck(root)?;
    Ok(())
}

#[test]
fn w16_h_shallow_rebase_above_and_across_boundary() -> Result {
    let temp = tempfile::tempdir()?;
    let origin = temp.path().join("origin");
    fs::create_dir(&origin)?;
    git(&origin, &["init", "-qb", "main"])?;
    for i in 1..=6 {
        fs::write(origin.join("main.txt"), format!("line {i}\n"))?;
        write_and_commit(&origin, &format!("c{i}"))?;
    }

    let shallow = temp.path().join("shallow");
    let url = format!("file://{}", origin.display());
    git(
        temp.path(),
        &["clone", "-q", "--depth=4", &url, path_str(&shallow)?],
    )?;
    // Branch off HEAD~1 (well above the depth=4 shallow graft at HEAD~3)
    git(&shallow, &["checkout", "-qb", "topic", "HEAD~1"])?;
    fs::write(shallow.join("topic.txt"), b"topic work\n")?;
    write_and_commit(&shallow, "topic commit")?;

    let repo = Repository::discover(&shallow)?;
    let outcome = repo.rebase(b"main", None, &commit_request())?;
    assert!(matches!(outcome, HistoryOutcome::Complete));
    assert_eq!(fs::read(shallow.join("main.txt"))?, b"line 6\n");
    assert_eq!(fs::read(shallow.join("topic.txt"))?, b"topic work\n");
    let parent = String::from_utf8(git(&shallow, &["rev-parse", "HEAD^"])?.stdout)?
        .trim()
        .to_string();
    let main_tip = String::from_utf8(git(&shallow, &["rev-parse", "main"])?.stdout)?
        .trim()
        .to_string();
    assert_eq!(parent, main_tip);

    // Rebase range that crosses the shallow boundary (merge-base behind depth=2 cut)
    // must fail cleanly without mutating HEAD.
    git(&origin, &["checkout", "-qb", "old-branch", "HEAD~5"])?;
    for i in 1..=3 {
        fs::write(origin.join("old.txt"), format!("old {i}\n"))?;
        write_and_commit(&origin, &format!("old-{i}"))?;
    }
    git(&origin, &["checkout", "-q", "main"])?;
    let cut = temp.path().join("shallow_cut");
    git(
        temp.path(),
        &[
            "clone",
            "-q",
            "--no-single-branch",
            "--depth=2",
            &url,
            path_str(&cut)?,
        ],
    )?;
    git(&cut, &["checkout", "-q", "old-branch"])?;
    let head_before = String::from_utf8(git(&cut, &["rev-parse", "HEAD"])?.stdout)?;
    let cut_repo = Repository::discover(&cut)?;
    let index_before = fs::read(cut.join(".git/index"))?;
    let Err(err) = cut_repo.rebase_with_options(
        rgit_core::write::RebaseOptions {
            root: true,
            ..Default::default()
        },
        &commit_request(),
    ) else {
        return Err("rebase crossing shallow boundary must fail cleanly".into());
    };
    assert!(
        err.to_string()
            .contains("rebase range crosses shallow boundary"),
        "{err}"
    );
    assert_eq!(fs::read(cut.join(".git/index"))?, index_before);
    assert!(!cut.join(".git/rgit-integration").exists());
    assert_eq!(
        String::from_utf8(git(&cut, &["rev-parse", "HEAD"])?.stdout)?,
        head_before
    );
    Ok(())
}

#[test]
fn w16_p6_distant_checkout_scaling_and_force_reuse() -> Result {
    let mut io_normal = Vec::new();
    let mut io_force = Vec::new();
    for &n in &[60usize, 120, 240] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        git(root, &["init", "-qb", "main"])?;
        for i in 0..n {
            let dir = root.join(format!("d{:02}", i / 20));
            fs::create_dir_all(&dir)?;
            fs::write(dir.join(format!("changed_{i:03}.txt")), format!("v1-{i}\n"))?;
            fs::write(dir.join(format!("same_{i:03}.txt")), format!("same-{i}\n"))?;
        }
        write_and_commit(root, "v1")?;
        git(root, &["checkout", "-qb", "other"])?;
        for i in 0..n {
            let dir = root.join(format!("d{:02}", i / 20));
            fs::write(dir.join(format!("changed_{i:03}.txt")), format!("v2-{i}\n"))?;
        }
        write_and_commit(root, "v2")?;
        git(root, &["gc", "-q"])?;
        git(root, &["checkout", "-q", "main"])?;

        let local = LocalRepository::discover(root)?;
        let (res, io) =
            measure_worktree_io(|| local.checkout(SwitchTarget::Existing(b"other"), false));
        res?;
        io_normal.push(io.file_opens + io.lstats);
        assert!(git(root, &["status", "--porcelain=v1"])?.stdout.is_empty());

        #[cfg(target_os = "linux")]
        let held = {
            let clean = root.join("d00/same_000.txt");
            let dirty = root.join("d00/same_001.txt");
            fs::write(&dirty, b"dirty!\n")?;
            [fs::File::open(clean)?, fs::File::open(dirty)?]
        };
        let (res, io) =
            measure_worktree_io(|| local.checkout(SwitchTarget::Existing(b"main"), true));
        res?;
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            let identity = |m: fs::Metadata| (m.dev(), m.ino());
            for (i, file) in held.iter().enumerate() {
                let path = root.join(format!("d00/same_{i:03}.txt"));
                assert_eq!(
                    identity(file.metadata()?) == identity(fs::metadata(&path)?),
                    i == 0
                );
                assert_eq!(fs::read(path)?, format!("same-{i}\n").as_bytes());
            }
        }
        io_force.push(io.file_opens + io.lstats);
        assert!(git(root, &["status", "--porcelain=v1"])?.stdout.is_empty());
        fsck(root)?;
    }
    assert!(
        io_normal[2] <= io_normal[0] * 6 + 64,
        "distant checkout I/O must scale linearly across n/2n/4n: {io_normal:?}"
    );
    assert!(
        io_force[2] <= io_force[0] * 6 + 64,
        "distant checkout -f I/O must scale linearly across n/2n/4n: {io_force:?}"
    );
    Ok(())
}

#[test]
fn w16_p7_merge_tree_rename_scaling_n_2n_4n() -> Result {
    let mut work = Vec::new();
    for &n in &[100usize, 200, 400] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        git(root, &["init", "-qb", "main"])?;
        fs::create_dir_all(root.join("old"))?;
        for i in 0..n {
            fs::write(
                root.join(format!("old/f{i:04}.txt")),
                format!("payload-{i:04}-line1\npayload-{i:04}-line2\n"),
            )?;
        }
        write_and_commit(root, "base")?;

        git(root, &["checkout", "-qb", "ours"])?;
        fs::create_dir_all(root.join("new"))?;
        for i in 0..n {
            fs::rename(
                root.join(format!("old/f{i:04}.txt")),
                root.join(format!("new/f{i:04}.txt")),
            )?;
        }
        write_and_commit(root, "rename all")?;

        git(root, &["checkout", "-qb", "theirs", "main"])?;
        for i in 0..(n / 10).max(5) {
            fs::write(
                root.join(format!("old/f{i:04}.txt")),
                format!("payload-{i:04}-line1\npayload-{i:04}-edited\n"),
            )?;
        }
        write_and_commit(root, "edit subset")?;

        let cgit_tree = String::from_utf8(
            git(root, &["merge-tree", "--write-tree", "ours", "theirs"])?.stdout,
        )?
        .trim()
        .to_string();

        let repo = Repository::discover(root)?;
        reset_hotpath_counters();
        let merged = repo.merge_tree(BStr::new(b"ours"), BStr::new(b"theirs"), None)?;
        let c = hotpath_counters();
        work.push(c.object_reads + c.tree_hashes);
        assert!(merged.conflicts.is_empty());
        assert_eq!(merged.id.to_string(), cgit_tree);
    }
    assert!(
        work[2] <= work[0] * 6 + 64,
        "merge-tree rename scaling blew up across n/2n/4n: {work:?}"
    );
    Ok(())
}

#[test]
fn w16_p8_status_directory_range_narrowing_n_2n_4n() -> Result {
    use std::io::Write;

    // Same-second index rows require content reads instead of lstat. Keep
    // every size on the same stat path even if setup crosses a second.
    let modified = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    let mut io_counts = Vec::new();
    for &dirs in &[20usize, 40, 80] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        git(root, &["init", "-qb", "main"])?;
        // Only the case-sensitive index walk searches directory slices.
        // Case folding builds a separate sorted list of normalized paths.
        git(root, &["config", "core.ignoreCase", "false"])?;
        for d in 0..dirs {
            let sub = root.join(format!("sub{d:03}"));
            fs::create_dir_all(&sub)?;
            for f in 0..5 {
                let mut file = fs::File::create(sub.join(format!("file{f}.txt")))?;
                writeln!(file, "d{d}f{f}")?;
                file.set_modified(modified)?;
            }
        }
        write_and_commit(root, "seed")?;
        // Add untracked files in several directories to exercise index range lookup.
        for d in (0..dirs).step_by(5) {
            fs::write(root.join(format!("sub{d:03}/untracked.tmp")), b"u\n")?;
        }
        let repo = Repository::discover(root)?;
        let ((entries, perf), io) = measure_worktree_io(|| {
            rgit_core::measure_status_perf(|| repo.status(UntrackedMode::All))
        });
        assert_eq!(perf.max_index_path_range, 5, "{dirs}: {perf:?}");
        let entries = entries?;
        io_counts.push(io.lstats + io.dir_opens);
        assert_eq!(entries.len(), dirs.div_ceil(5));
        assert!(
            entries
                .iter()
                .all(|e| e.index == b'?' && e.worktree == b'?')
        );
    }
    assert!(
        io_counts[2] <= io_counts[0] * 6 + 64,
        "status worktree I/O must scale linearly across n/2n/4n: {io_counts:?}"
    );
    Ok(())
}

#[cfg(all(unix, feature = "failpoints", debug_assertions))]
#[test]
fn w16_f_sparse_index_failpoint_child() -> Result {
    let Ok(path) = std::env::var("RGIT_W16_FAILPOINT_REPO") else {
        return Ok(());
    };
    let local = LocalRepository::discover(Path::new(&path))?;
    let Err(err) = local.checkout(SwitchTarget::Existing(b"other"), false) else {
        return Err("failpoint must interrupt checkout".into());
    };
    assert!(
        err.to_string().contains("failpoint") || err.to_string().contains("injected"),
        "unexpected error: {err}"
    );
    Ok(())
}

#[cfg(all(unix, feature = "failpoints", debug_assertions))]
#[test]
fn w16_f_sparse_index_failpoint_recovery() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-qb", "main"])?;
    fs::create_dir_all(root.join("a"))?;
    fs::create_dir_all(root.join("b"))?;
    fs::write(root.join("a/f.txt"), b"v1\n")?;
    fs::write(root.join("b/out.txt"), b"out\n")?;
    write_and_commit(root, "v1")?;
    git(root, &["checkout", "-qb", "other"])?;
    fs::write(root.join("a/f.txt"), b"v2\n")?;
    write_and_commit(root, "v2")?;
    git(root, &["checkout", "-q", "main"])?;

    let repo = Repository::discover(root)?;
    let local = LocalRepository::discover(root)?;
    repo.sparse_checkout_with_options(
        SparseAction::Init(Some(true)),
        SparseOptions {
            sparse_index: Some(true),
            skip_checks: false,
        },
    )?;
    repo.sparse_checkout_with_options(
        SparseAction::Set(Some(true), &[b"a".to_vec()]),
        SparseOptions {
            sparse_index: Some(true),
            skip_checks: false,
        },
    )?;

    // Inject failpoint during checkout journal recovery on sparse-index repo
    let out = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "wave16_sparse_worktree_shallow::w16_f_sparse_index_failpoint_child",
            "--test-threads=1",
        ])
        .env("RGIT_FAILPOINT", "checkout.journal-published:error")
        .env("RGIT_W16_FAILPOINT_REPO", root)
        .output()?;
    assert!(
        out.status.success(),
        "failpoint child failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Next checkout recovers cleanly via journal and preserves sparse index S b/
    local.checkout(SwitchTarget::Existing(b"other"), false)?;
    assert_eq!(fs::read(root.join("a/f.txt"))?, b"v2\n");
    let ls = String::from_utf8(git(root, &["ls-files", "-v", "--sparse"])?.stdout)?;
    assert!(
        ls.contains("S b/"),
        "recovered sparse checkout lost S b/:\n{ls}"
    );
    fsck(root)?;
    Ok(())
}

#[test]
fn rebase_resume_rechecks_pending_shallow_cuts() -> Result {
    use rgit_core::write::HistoryAction;
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-qb", "main"])?;
    fs::write(root.join("f"), b"base\n")?;
    write_and_commit(root, "base")?;
    git(root, &["branch", "topic"])?;
    fs::write(root.join("f"), b"main\n")?;
    write_and_commit(root, "main")?;
    git(root, &["checkout", "-q", "topic"])?;
    fs::write(root.join("f"), b"conflict\n")?;
    write_and_commit(root, "conflict")?;
    fs::write(root.join("g"), b"next\n")?;
    write_and_commit(root, "next")?;
    let tip = git(root, &["rev-parse", "HEAD"])?.stdout;
    let repo = Repository::discover(root)?;
    assert!(matches!(
        repo.rebase(b"main", None, &commit_request())?,
        HistoryOutcome::Conflicted(_)
    ));
    fs::write(root.join(".git/shallow"), &tip)?;
    let index = fs::read(root.join(".git/index"))?;
    for action in [HistoryAction::Skip, HistoryAction::Continue] {
        let Err(err) = repo.recover_history(HistoryKind::Rebase, action, &commit_request()) else {
            return Err("resumed across new shallow cut".into());
        };
        assert!(
            err.to_string()
                .contains("rebase range crosses shallow boundary"),
            "{err}"
        );
        assert_eq!(fs::read(root.join(".git/index"))?, index);
    }
    repo.recover_history(HistoryKind::Rebase, HistoryAction::Abort, &commit_request())?;
    assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, tip);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn missing_sparse_index_rejects_case_collisions_before_writes() -> Result {
    let temp = tempfile::tempdir()?;
    let origin = temp.path().join("origin");
    fs::create_dir_all(origin.join("a"))?;
    git(&origin, &["init", "-qb", "main"])?;
    fs::write(origin.join("a/F"), b"1")?;
    fs::write(origin.join("a/f"), b"2")?;
    write_and_commit(&origin, "collision")?;
    let root = temp.path().join("clone");
    git(
        temp.path(),
        &["clone", "-q", "--no-checkout", "origin", "clone"],
    )?;
    git(&root, &["config", "core.ignoreCase", "true"])?;
    let repo = Repository::discover(&root)?;
    repo.sparse_checkout_with_options(
        SparseAction::Set(Some(true), &[b"a".to_vec()]),
        SparseOptions {
            sparse_index: Some(true),
            skip_checks: false,
        },
    )?;
    let local = LocalRepository::discover(&root)?;
    assert!(
        local
            .checkout(SwitchTarget::Existing(b"HEAD"), false)
            .is_err()
    );
    assert!(!root.join(".git/index").exists());
    assert!(!root.join("a").exists());
    Ok(())
}

#[test]
fn damaged_packed_preimage_prevents_forced_overwrite() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    fs::write(root.join("file"), b"irreplaceable old contents\n")?;
    write_and_commit(root, "base")?;
    git(root, &["checkout", "-qb", "other"])?;
    fs::write(root.join("file"), b"new contents\n")?;
    write_and_commit(root, "tip")?;
    git(root, &["checkout", "-q", "main"])?;
    let oid = String::from_utf8(git(root, &["rev-parse", "HEAD:file"])?.stdout)?;
    let id = oid.trim();
    let input = root.join("ids");
    fs::write(&input, &oid)?;
    let packed = git_command(root)
        .args(["pack-objects", ".git/objects/pack/pack"])
        .stdin(fs::File::open(input)?)
        .output()?;
    assert!(packed.status.success(), "{packed:?}");
    fs::remove_file(root.join(format!(".git/objects/{}/{}", &id[..2], &id[2..])))?;
    let pack = root.join(format!(
        ".git/objects/pack/pack-{}.pack",
        String::from_utf8(packed.stdout)?.trim()
    ));
    let mut bytes = fs::read(&pack)?;
    bytes[20] ^= 1;
    fs::remove_file(&pack)?;
    fs::write(pack, bytes)?;
    let local = LocalRepository::discover(root)?;
    assert!(
        local
            .checkout(SwitchTarget::Existing(b"other"), true)
            .is_err()
    );
    assert_eq!(
        fs::read(root.join("file"))?,
        b"irreplaceable old contents\n"
    );
    assert_eq!(
        git(root, &["symbolic-ref", "HEAD"])?.stdout,
        b"refs/heads/main\n"
    );
    Ok(())
}

#[test]
fn checkout_refreshes_racy_rows_when_another_file_is_added() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-qb", "main"])?;
    git(root, &["config", "core.trustctime", "false"])?;
    let file = root.join("carried");
    fs::write(&file, b"first\n")?;
    let stamp = std::time::SystemTime::now() - std::time::Duration::from_secs(120);
    let touch = |path: &Path| {
        fs::OpenOptions::new()
            .write(true)
            .open(path)?
            .set_modified(stamp)
    };
    touch(&file)?;
    write_and_commit(root, "one")?;
    git(root, &["checkout", "-qb", "other"])?;
    fs::write(root.join("added"), b"more\n")?;
    write_and_commit(root, "two")?;
    git(root, &["checkout", "-q", "main"])?;
    fs::write(&file, b"dirty\n")?;
    touch(&file)?;
    touch(&root.join(".git/index"))?;
    let local = LocalRepository::discover(root)?;
    local.checkout(SwitchTarget::Existing(b"other"), false)?;
    assert_eq!(fs::read(file)?, b"dirty\n");
    assert_eq!(git(root, &["diff", "--name-only"])?.stdout, b"carried\n");
    Ok(())
}
