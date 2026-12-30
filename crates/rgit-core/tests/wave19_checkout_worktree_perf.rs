//! Wave 19 Lane 2 deterministic scaling & parity regression tests for
//! incremental/distant checkout (PWR-1226) and streaming `ls-files`, single-pass
//! `status`, and `add -A` (PWR-1233).

use std::error::Error;
use std::fs;
use std::path::Path;
use std::process::Command;

use rgit_core::write::{AddOptions, CheckoutOptions, LocalRepository, SwitchTarget};
use rgit_core::{Repository, StatusOptions, UntrackedMode};

type TestResult = Result<(), Box<dyn Error>>;

fn git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Wave19")
        .env("GIT_AUTHOR_EMAIL", "w19@example.com")
        .env("GIT_COMMITTER_NAME", "Wave19")
        .env("GIT_COMMITTER_EMAIL", "w19@example.com")
        .args(args)
        .output()?;
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?)
}

fn init_nested_repo(dir: &Path, dirs: usize, files_per_dir: usize) -> TestResult {
    git(dir, &["init", "-q", "-b", "main"])?;
    for d in 0..dirs {
        let sub = dir.join(format!("pkg_{d:02}"));
        fs::create_dir_all(&sub)?;
        for f in 0..files_per_dir {
            fs::write(
                sub.join(format!("file_{f:03}.txt")),
                format!("dir={d} file={f} v1\n"),
            )?;
        }
    }
    git(dir, &["add", "-A"])?;
    git(dir, &["commit", "-q", "-m", "v1"])?;
    Ok(())
}

#[test]
fn incremental_one_parent_checkout_preserves_cache_tree_and_parity() -> TestResult {
    for (dirs, per_dir) in [(10, 20), (20, 20), (40, 20)] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init_nested_repo(root, dirs, per_dir)?;

        // Commit 2 modifies only 1 file out of N.
        let target_file = root.join("pkg_00/file_000.txt");
        fs::write(&target_file, "dir=0 file=0 v2\n")?;
        git(root, &["add", "pkg_00/file_000.txt"])?;
        git(root, &["commit", "-q", "-m", "v2"])?;
        let v1_oid = git(root, &["rev-parse", "HEAD~1"])?.trim().to_owned();

        // Commit 3 has the exact same root tree as Commit 2 (empty commit).
        git(root, &["commit", "-q", "--allow-empty", "-m", "v2-empty"])?;

        // 1. Same-tree checkout fast-path (v2-empty -> HEAD~1).
        let local = LocalRepository::discover(root)?;
        local.checkout_with_options(
            SwitchTarget::Detached(b"HEAD~1"),
            CheckoutOptions {
                quiet: true,
                ..Default::default()
            },
        )?;
        assert_eq!(git(root, &["status", "--porcelain=v1"])?, "");

        // 2. One-parent incremental checkout (v2 -> v1).
        let local = LocalRepository::discover(root)?;
        local.checkout_with_options(
            SwitchTarget::Detached(b"HEAD~1"),
            CheckoutOptions {
                quiet: true,
                ..Default::default()
            },
        )?;
        assert_eq!(git(root, &["rev-parse", "HEAD"])?.trim(), v1_oid);
        assert_eq!(fs::read_to_string(&target_file)?, "dir=0 file=0 v1\n");
        assert_eq!(git(root, &["status", "--porcelain=v1"])?, "");

        // 3. Verify TREE cache-tree extension survived incremental splicing.
        let raw_idx = fs::read(root.join(".git/index"))?;
        let has_tree = raw_idx.windows(4).any(|w| w == b"TREE");
        assert!(
            has_tree,
            "expected TREE cache-tree extension after incremental checkout"
        );

        // 4. Dirty target file must refuse overwrite.
        fs::write(&target_file, "local dirty edit\n")?;
        let local = LocalRepository::discover(root)?;
        let err = local.checkout_with_options(
            SwitchTarget::Existing(b"main"),
            CheckoutOptions {
                quiet: true,
                ..Default::default()
            },
        );
        assert!(
            err.is_err(),
            "checkout must refuse overwriting dirty tracked file"
        );
        assert_eq!(fs::read_to_string(&target_file)?, "local dirty edit\n");
    }
    Ok(())
}

#[test]
fn distant_checkout_matches_c_git_across_adds_mods_deletes() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init_nested_repo(root, 15, 10)?;

    for d in 0..7 {
        for f in 0..10 {
            fs::write(
                root.join(format!("pkg_{d:02}/file_{f:03}.txt")),
                format!("updated d={d} f={f}\n"),
            )?;
        }
    }
    for d in 7..9 {
        for f in 0..10 {
            fs::remove_file(root.join(format!("pkg_{d:02}/file_{f:03}.txt")))?;
        }
    }
    fs::create_dir_all(root.join("added_pkg"))?;
    for f in 0..20 {
        fs::write(
            root.join(format!("added_pkg/new_{f:03}.txt")),
            format!("brand new {f}\n"),
        )?;
    }
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-q", "-m", "distant"])?;

    let local = LocalRepository::discover(root)?;
    local.checkout_with_options(
        SwitchTarget::Detached(b"HEAD~1"),
        CheckoutOptions {
            quiet: true,
            ..Default::default()
        },
    )?;
    assert_eq!(git(root, &["status", "--porcelain=v1"])?, "");
    assert!(!root.join("added_pkg/new_000.txt").exists());
    assert!(root.join("pkg_07/file_000.txt").exists());
    assert_eq!(
        fs::read_to_string(root.join("pkg_00/file_000.txt"))?,
        "dir=0 file=0 v1\n"
    );

    let local = LocalRepository::discover(root)?;
    local.checkout_with_options(
        SwitchTarget::Existing(b"main"),
        CheckoutOptions {
            quiet: true,
            ..Default::default()
        },
    )?;
    assert_eq!(git(root, &["status", "--porcelain=v1"])?, "");
    assert!(root.join("added_pkg/new_019.txt").exists());
    assert!(!root.join("pkg_07/file_000.txt").exists());
    assert_eq!(
        fs::read_to_string(root.join("pkg_00/file_000.txt"))?,
        "updated d=0 f=0\n"
    );
    Ok(())
}

#[test]
fn streaming_visit_cached_index_matches_list_files() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init_nested_repo(root, 10, 15)?;

    let repo = Repository::discover(root)?;
    let listed = repo.list_files(&Default::default(), &[])?;
    let mut visited = Vec::new();
    let ok = repo.visit_cached_index(|path, mode, id, stage, _assume_valid, _skip_worktree| {
        visited.push((path.to_vec(), stage, mode, id));
        Ok(())
    })?;
    assert!(ok, "plain v2 index should use streaming visit_cached_index");
    assert_eq!(visited.len(), listed.index.len());
    for (v, l) in visited.iter().zip(listed.index.iter()) {
        assert_eq!(v.0, l.path);
        assert_eq!(u32::from(v.1), l.stage);
        assert_eq!(v.2, l.mode);
        assert_eq!(v.3, l.id);
    }
    Ok(())
}

#[test]
fn status_single_pass_handles_tracked_files_inside_ignored_dirs() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init_nested_repo(root, 22, 50)?;

    fs::write(root.join(".gitignore"), "ignored_box/\n")?;
    fs::create_dir_all(root.join("ignored_box"))?;
    fs::write(root.join("ignored_box/tracked_clean.txt"), "clean\n")?;
    fs::write(root.join("ignored_box/tracked_dirty.txt"), "before\n")?;
    git(root, &["add", ".gitignore"])?;
    git(
        root,
        &[
            "add",
            "-f",
            "ignored_box/tracked_clean.txt",
            "ignored_box/tracked_dirty.txt",
        ],
    )?;
    git(root, &["commit", "-q", "-m", "ignored-box"])?;

    fs::write(root.join("ignored_box/untracked_hidden.txt"), "hide\n")?;
    fs::write(root.join("ignored_box/tracked_dirty.txt"), "after\n")?;
    fs::write(root.join("pkg_05/visible_untracked.txt"), "show\n")?;
    fs::write(root.join("pkg_03/file_001.txt"), "modified tracked\n")?;
    fs::remove_file(root.join("pkg_04/file_002.txt"))?;

    let expected = git(root, &["status", "--porcelain=v1"])?;
    let repo = Repository::discover(root)?;
    let report = repo.status_report(StatusOptions {
        untracked: UntrackedMode::Normal,
        ..Default::default()
    })?;

    let mut actual = String::new();
    for t in &report.tracked {
        actual.push(t.entry.index as char);
        actual.push(t.entry.worktree as char);
        actual.push(' ');
        actual.push_str(std::str::from_utf8(&t.entry.path)?);
        actual.push('\n');
    }
    for u in &report.untracked {
        actual.push_str("?? ");
        actual.push_str(std::str::from_utf8(u)?);
        actual.push('\n');
    }
    assert_eq!(actual, expected);
    Ok(())
}

#[test]
fn add_all_single_pass_clean_and_dirty_matches_c_git() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    init_nested_repo(root, 12, 50)?;

    let repo = Repository::discover(root)?;
    let clean_out = repo.add_with_options(
        &[],
        AddOptions {
            all: true,
            ..Default::default()
        },
    )?;
    assert!(clean_out.embedded.is_empty());
    assert_eq!(git(root, &["status", "--porcelain=v1"])?, "");

    fs::write(root.join("pkg_00/file_000.txt"), "edited\n")?;
    fs::remove_file(root.join("pkg_01/file_005.txt"))?;
    fs::write(root.join("pkg_02/brand_new.txt"), "new\n")?;

    let repo = Repository::discover(root)?;
    repo.add_with_options(
        &[],
        AddOptions {
            all: true,
            ..Default::default()
        },
    )?;
    let status = git(root, &["status", "--porcelain=v1"])?;
    assert_eq!(
        status,
        "M  pkg_00/file_000.txt\nD  pkg_01/file_005.txt\nA  pkg_02/brand_new.txt\n"
    );
    Ok(())
}
