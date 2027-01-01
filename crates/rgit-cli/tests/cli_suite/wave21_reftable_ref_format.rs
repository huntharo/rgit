//! PWR-1287. Compare mixed packed headers and locked reftable batches with Git.
use crate::support::{Result, git, same};
#[cfg(any(debug_assertions, target_os = "linux"))]
use crate::wave6_support::pipe;
use crate::wave6_support::{Driver, init, run, success};

#[test]
fn mixed_header_batches_and_folded_scans() -> Result {
    for hash in ["sha1", "sha256"] {
        for backend in ["files", "reftable"] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            if !init(root, hash, backend)? {
                continue;
            }
            git(root, &["config", "core.ignorecase", "true"])?;
            git(root, &["tag", "-a", "-m", "annotated", "Release-1"])?;
            let mut edits = String::new();
            for i in 0..40 {
                let blob = success(
                    Driver::Git,
                    root,
                    &["hash-object", "-w", "--stdin"],
                    format!("value {i}").as_bytes(),
                )?;
                edits.push_str(&format!(
                    "create refs/tags/Blob-{i} {}",
                    std::str::from_utf8(&blob)?
                ));
            }
            edits.push_str("create refs/tags/commit HEAD\ncreate refs/tags/alias Release-1\n");
            success(
                Driver::Git,
                root,
                &["update-ref", "--stdin"],
                edits.as_bytes(),
            )?;
            git(root, &["repack", "-ad"])?;
            git(root, &["pack-refs", "--all"])?;
            same(root, &["for-each-ref"])?;
            for count in ["15", "16", "100"] {
                same(
                    root,
                    &[
                        "for-each-ref",
                        &format!("--count={count}"),
                        "--format=%(objectname) %(objecttype) %(objectsize) %(refname)",
                    ],
                )?;
            }
            same(
                root,
                &["for-each-ref", "--sort=-version:refname", "refs/tags/"],
            )?;
            same(root, &["for-each-ref", "--ignore-case", "refs/tags/blob-*"])?;
            if backend == "reftable" {
                let before = git(root, &["show-ref"])?.stdout;
                for alias in ["refs/tags/blob-0", "refs/tags/BLOB-0/nested"] {
                    let refused = run(Driver::Rgit, root, &["update-ref", alias, "HEAD"], b"")?;
                    assert!(!refused.status.success(), "{alias}");
                    assert_eq!(git(root, &["show-ref"])?.stdout, before);
                }
            }
        }
    }
    Ok(())
}

#[cfg(any(debug_assertions, target_os = "linux"))]
fn batch(root: &std::path::Path, n: usize) -> Result<Vec<u8>> {
    let old = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
    git(root, &["commit", "--allow-empty", "-qm", "second"])?;
    let new = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
    let mut create = String::new();
    let mut update = String::new();
    for i in 0..n {
        create.push_str(&format!("create refs/heads/b_{i} {old}"));
        if i < 1000 {
            update.push_str(&format!("update refs/heads/b_{i} {} {old}", new.trim()));
        }
    }
    success(
        Driver::Git,
        root,
        &["update-ref", "--stdin"],
        create.as_bytes(),
    )?;
    git(root, &["pack-refs", "--all"])?;
    Ok(update.into_bytes())
}

#[cfg(debug_assertions)]
#[test]
fn crash_before_list_publication_and_stale_batch_cas() -> Result {
    use crate::wave6_support::command;
    use std::fs;
    for cut in ["update-ref.prepared", "reftable.table-written"] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        if !init(root, "sha256", "reftable")? {
            continue;
        }
        let updates = batch(root, 1500)?;
        let args = ["update-ref", "--stdin"];
        let manifest = root.join(".git/reftable/tables.list");
        let lock = manifest.with_extension("list.lock");
        let before = fs::read(&manifest)?;
        let refs = git(root, &["show-ref"])?.stdout;
        let crash = pipe(
            command(Driver::Rgit, root)
                .current_dir(root)
                .env("RGIT_FAILPOINT", cut)
                .args(args),
            &updates,
        )?;
        assert!(!crash.status.success() && lock.is_file(), "{cut} {crash:?}");
        assert_eq!(fs::read(&manifest)?, before);
        assert_eq!(git(root, &["show-ref"])?.stdout, refs);
        let stale = fs::read(&lock)?;
        assert!(
            !run(
                Driver::Rgit,
                root,
                &["-c", "reftable.lockTimeout=0", "update-ref", "--stdin"],
                &updates
            )?
            .status
            .success()
        );
        assert_eq!(fs::read(&lock)?, stale);
        fs::remove_file(lock)?; // The fixture has waited for its aborted writer.
        git(root, &["update-ref", "refs/heads/b_999", "HEAD"])?;
        let successor = git(root, &["show-ref"])?.stdout;
        assert!(!run(Driver::Rgit, root, &args, &updates)?.status.success());
        assert_eq!(git(root, &["show-ref"])?.stdout, successor);
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn indexed_batch_table_syscall_budget() -> Result {
    use std::process::Command;
    if !Command::new("strace")
        .args(["-yy", "-e", "trace=pread64,statx", "true"])
        .output()
        .is_ok_and(|out| out.status.success())
    {
        eprintln!("SKIP table syscall counts, strace or tracing unavailable");
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    if !init(root, "sha1", "reftable")? {
        return Ok(());
    }
    let updates = batch(root, 20_000)?;
    let trace = root.join("trace");
    let result = pipe(
        Command::new("strace")
            .args(["-yy", "-e", "trace=pread64,statx", "-o"])
            .arg(&trace)
            .arg(env!("CARGO_BIN_EXE_rgit"))
            .arg("-C")
            .arg(root)
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .args(["update-ref", "--stdin"]),
        &updates,
    )?;
    assert!(result.status.success(), "{result:?}");
    let trace = std::fs::read_to_string(trace)?;
    let count = |call: &str| {
        trace
            .lines()
            .filter(|line| {
                line.starts_with(call) && line.contains("/reftable/") && line.contains(".ref>")
            })
            .count()
    };
    let (reads, stats) = (count("pread64("), count("statx("));
    eprintln!("table pread64={reads}, statx={stats}");
    assert!(
        (1..=32).contains(&reads) && stats <= 8,
        "{reads} reads, {stats} stats"
    );
    Ok(())
}
