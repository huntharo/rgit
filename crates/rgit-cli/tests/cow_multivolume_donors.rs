//! PWR-667. C Git supplies independent indexes and bytes. Each source is
//! rewritten separately so the extent probe identifies the winning donor.
use crate::{
    cow_reflink_worktree::{Probe, clean, init, payload, rgit_command, unshare},
    support::{Result, git},
};
use std::{
    fs,
    os::unix::fs::{MetadataExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output},
};

const FILE: &str = "dir/data";
const SIZE: usize = 256 * 1024;

fn repository(root: &Path) -> Result<PathBuf> {
    let main = root.join("main");
    init(&main, "sha256", "files")?;
    fs::create_dir(main.join("dir"))?;
    fs::write(main.join(FILE), payload(1, SIZE))?;
    git(&main, &["add", FILE])?;
    git(&main, &["commit", "-qm", "payload"])?;
    Ok(main)
}

fn link(main: &Path, root: &Path, name: &str) -> Result<PathBuf> {
    let path = root.join(name);
    git(
        main,
        &[
            "worktree",
            "add",
            "--detach",
            "-q",
            path.to_str().ok_or("path")?,
            "HEAD",
        ],
    )?;
    unshare(&path.join(FILE))?;
    Ok(path)
}

fn add(main: &Path, target: &Path) -> Command {
    let mut cmd = rgit_command(main);
    cmd.env("RGIT_TEST_COUNT_IO", "1")
        .args(["worktree", "add", "--detach"])
        .arg(target)
        .arg("HEAD");
    cmd
}

fn check(out: Output, target: &Path) -> Result<String> {
    let trace = String::from_utf8(out.stderr)?;
    assert!(out.status.success(), "{trace}");
    assert_eq!(fs::read(target.join(FILE))?, payload(1, SIZE));
    clean(target)?;
    Ok(trace)
}

fn counts(trace: &str, scans: usize, reads: usize) {
    if cfg!(debug_assertions) && cfg!(any(target_os = "linux", target_os = "macos")) {
        assert_eq!(
            trace.matches("rgit-test-io cow-linked-scan ").count(),
            scans,
            "{trace}"
        );
        assert_eq!(
            trace.matches("rgit-test-io cow-index ").count(),
            reads,
            "{trace}"
        );
    }
}

#[test]
fn primary_hit_never_enumerates_linked_donors() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let probe = Probe::new(&root);
    let main = repository(&root)?;
    let other = link(&main, &root, "other")?;
    let target = root.join("target");
    let trace = check(add(&main, &target).output()?, &target)?;
    if probe.cow {
        counts(&trace, 0, 1);
    }
    probe.assert_sharing(&main.join(FILE), &target.join(FILE), true);
    probe.assert_sharing(&other.join(FILE), &target.join(FILE), false);
    Ok(())
}

#[test]
fn off_volume_roots_do_not_consume_the_four_slots() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let first = root.join("first");
    let second = std::env::var_os("RGIT_TEST_SECOND_VOLUME")
        .map(tempfile::tempdir_in)
        .transpose()?;
    let dest = second
        .as_ref()
        .map_or(root.as_path(), |d| d.path())
        .canonicalize()?;
    let simulated = second.is_none();
    if simulated {
        if !cfg!(debug_assertions) {
            eprintln!("SKIP: set RGIT_TEST_SECOND_VOLUME for two-volume release checks");
            return Ok(());
        }
        eprintln!("SKIP: no second volume supplied, simulating off-volume roots");
    } else {
        assert_ne!(fs::metadata(&root)?.dev(), fs::metadata(&dest)?.dev());
    }
    let probe = Probe::new(&dest);
    let main = repository(&first)?;
    for n in 0..5 {
        link(&main, &first, &format!("a{n}"))?;
    }
    let donor = link(&main, &dest, "z-source")?;
    for (name, source, expected) in [
        ("auto", None, true),
        ("explicit", Some(&donor), true),
        ("off-volume", Some(&main), false),
        ("configured", None, false),
    ] {
        if name == "configured" {
            git(&main, &["config", "checkout.reflinkSource", "."])?;
        }
        let target = dest.join(name);
        let mut cmd = add(&main, &target);
        if simulated {
            cmd.env("RGIT_TEST_COW_OTHER_VOLUME", &first);
        }
        if let Some(source) = source {
            cmd.arg("--reflink-source").arg(source);
        }
        let trace = check(cmd.output()?, &target)?;
        counts(&trace, usize::from(name == "auto"), usize::from(expected));
        probe.assert_sharing(&donor.join(FILE), &target.join(FILE), expected);
        assert_eq!(
            git(&target, &["write-tree"])?.stdout,
            git(&main, &["rev-parse", "HEAD^{tree}"])?.stdout
        );
    }
    Ok(())
}

#[test]
fn bounded_order_skips_corrupt_indexes_and_refuses_symlink_parents() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let probe = Probe::new(&root);
    let main = repository(&root)?;
    // Live main is excluded. Creation order differs from administrative order.
    let fifth = link(&main, &root, "e")?;
    let fourth = link(&main, &root, "d")?;
    let third = link(&main, &root, "c")?;
    let second = link(&main, &root, "b")?;
    link(&main, &root, "a")?;
    fs::write(main.join(".git/worktrees/a/index"), b"corrupt")?;
    fs::rename(second.join("dir"), root.join("outside"))?;
    symlink(root.join("outside"), second.join("dir"))?;
    fs::write(third.join(FILE), payload(2, SIZE))?;
    for good in [true, false] {
        if !good {
            fs::write(fourth.join(FILE), payload(3, SIZE))?;
        }
        fs::remove_file(main.join(FILE))?;
        let out = rgit_command(&main)
            .env("RGIT_TEST_COUNT_IO", "1")
            .args(["reset", "--hard", "HEAD"])
            .output()?;
        let trace = check(out, &main)?;
        counts(&trace, 1, 4);
        probe.assert_sharing(&fourth.join(FILE), &main.join(FILE), good);
        probe.assert_sharing(&fifth.join(FILE), &main.join(FILE), false);
        probe.assert_sharing(&root.join("outside/data"), &main.join(FILE), false);
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn decoded_budget_includes_rows_and_expanded_paths_across_donors() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let probe = Probe::new(&root);
    let main = repository(&root)?;
    let donor = link(&main, &root, "a")?;
    fs::write(main.join(FILE), payload(2, SIZE))?;
    git(&donor, &["update-index", "--index-version=4"])?;
    let bytes = fs::metadata(main.join(".git/index"))?.len()
        + fs::metadata(main.join(".git/worktrees/a/index"))?.len();
    // Each one-row view costs 12 additional bytes. Only v4 expands its path.
    let exact = bytes + 24 + FILE.len() as u64;
    for (name, limit, expected) in [("short", exact - 1, false), ("works", exact, true)] {
        let target = root.join(name);
        let trace = check(
            add(&main, &target)
                .env("RGIT_TEST_COW_INDEX_BUDGET", limit.to_string())
                .output()?,
            &target,
        )?;
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            assert_eq!(
                trace.matches("rgit-test-io cow-decoded ").count(),
                1 + usize::from(expected),
                "{trace}"
            );
        }
        probe.assert_sharing(&donor.join(FILE), &target.join(FILE), expected);
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn raced_primary_and_same_size_mismatch_retry_the_next_donor() -> Result {
    use crate::lifecycle_support::crash::Paused;
    if !cfg!(any(target_os = "macos", target_os = "linux")) {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let probe = Probe::new(&root);
    let main = repository(&root)?;
    let mismatch = link(&main, &root, "a")?;
    let donor = link(&main, &root, "b")?;
    fs::write(mismatch.join(FILE), payload(9, SIZE))?;
    let target = root.join("destination");
    let paused = Paused::spawn(&mut add(&main, &target), "cow.before-clone")?;
    fs::write(main.join(FILE), payload(3, SIZE))?;
    let trace = check(paused.release()?, &target)?;
    counts(&trace, 1, 3);
    probe.assert_sharing(&donor.join(FILE), &target.join(FILE), true);
    probe.assert_sharing(&mismatch.join(FILE), &target.join(FILE), false);
    assert_eq!(fs::read(main.join(FILE))?, payload(3, SIZE));
    Ok(())
}

#[test]
fn cli_config_and_marker_pins_are_exclusive_in_precedence_order() -> Result {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let probe = Probe::new(&root);
    let main = repository(&root)?;
    let donor = link(&main, &root, "chosen")?;
    let target = root.join("target");
    git(&main, &["config", "checkout.reflinkSource", "."])?;
    let trace = check(
        add(&main, &target)
            .arg("--reflink-source=chosen")
            .output()?,
        &target,
    )?;
    counts(&trace, 0, 1);
    probe.assert_sharing(&donor.join(FILE), &target.join(FILE), true);
    assert_eq!(
        fs::read(main.join(".git/worktrees/target/reflink-source"))?,
        b"worktrees/chosen\n"
    );
    // Command configuration applies only to this checkout.
    fs::remove_file(target.join(FILE))?;
    let disabled = rgit_command(&target)
        .env("RGIT_TEST_COUNT_IO", "1")
        .args(["-c", "checkout.reflink=false", "reset", "--hard", "HEAD"])
        .output()?;
    counts(&check(disabled, &target)?, 0, 0);
    probe.assert_sharing(&main.join(FILE), &target.join(FILE), false);

    for (alias, configured, winner) in [
        ("auto", true, Some(&main)),
        ("true", false, Some(&donor)),
        ("false", false, None),
        ("auto", false, None),
    ] {
        git(&main, &["config", "checkout.reflink", alias])?;
        if alias == "true" {
            git(&main, &["config", "--unset", "checkout.reflinkSource"])?;
        }
        if !configured && alias == "auto" {
            fs::write(donor.join(FILE), payload(5, SIZE))?;
        }
        fs::remove_file(target.join(FILE))?;
        let out = rgit_command(&target)
            .env("RGIT_TEST_COUNT_IO", "1")
            .args(["reset", "--hard", "HEAD"])
            .output()?;
        let trace = check(out, &target)?;
        counts(&trace, 0, usize::from(alias != "false"));
        for source in [&main, &donor] {
            probe.assert_sharing(
                &source.join(FILE),
                &target.join(FILE),
                winner == Some(source),
            );
        }
    }
    Ok(())
}
