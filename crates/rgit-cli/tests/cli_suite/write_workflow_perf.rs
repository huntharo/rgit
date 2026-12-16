//! Keep counters on the invoking thread, including for the local pull peer.
use crate::support::{Result, git, git_command, in_process};
use rgit_core::store::{HotpathCounters, hotpath_counters, reset_hotpath_counters};
use std::{
    fs,
    io::{Seek, Write},
    path::Path,
    process::{Command, Output, Stdio},
};

fn isolated(root: &Path, program: &str) -> Command {
    let settings = git_command(root);
    let mut command = Command::new(program);
    command.current_dir(root);
    for (k, v) in settings.get_envs() {
        if let Some(value) = v {
            command.env(k, value);
        } else {
            command.env_remove(k);
        }
    }
    command
}

fn run(root: &Path, args: &[&str]) -> Result<Output> {
    let mut command = isolated(root, env!("CARGO_BIN_EXE_rgit"));
    command.args(args);
    reset_hotpath_counters();
    in_process(&command, &[])
}

fn measure(root: &Path, args: &[&str]) -> Result<HotpathCounters> {
    let output = run(root, args)?;
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let w = hotpath_counters();
    eprintln!("{args:?} {w:?}");
    assert_eq!(w.pack_verifies, 0);
    assert!(w.pack_catalog_opens < 32);
    Ok(w)
}

fn fixture(root: &Path, n: usize) -> Result {
    git(root, &["init", "-qb", "main"])?;
    for i in 0..n {
        let dir = root.join(format!("d{i}"));
        fs::create_dir(&dir)?;
        fs::write(dir.join("file"), format!("{i}\n"))?;
    }
    git(root, &["add", "."])?;
    git(root, &["commit", "-qm", "base"])?;
    git(root, &["branch", "base"])?;
    fs::write(root.join("d0/file"), "advanced\n")?;
    git(root, &["commit", "-qam", "advance"])?;
    git(root, &["repack", "-adq"])?;
    git(root, &["checkout", "-q", "base"])?;
    Ok(())
}

const MERGE: &[&str] = &["merge", "--no-ff", "--no-commit", "main"];
const COMMIT: &[&str] = &["commit", "-q", "-m", "resolved"];

#[test]
fn small_delta_and_post_merge_commit() -> Result {
    for n in [16, 32, 64] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fixture(root, n)?;
        let remote = tempfile::tempdir()?;
        let url = remote.path().to_str().ok_or("non-UTF8 path")?;
        git(root, &["clone", "--bare", ".", url])?;
        git(root, &["remote", "add", "origin", url])?;
        for name in ["base", "main"] {
            git(
                root,
                &["update-ref", &format!("refs/remotes/origin/{name}"), name],
            )?;
        }
        let target = git(root, &["rev-parse", "main^{tree}"])?.stdout;
        let checkout = measure(root, &["checkout", "--detach", "main"])?;
        assert_eq!(fs::read(root.join("d0/file"))?, b"advanced\n");
        git(root, &["checkout", "-q", "base"])?;
        // A rewrite may smudge a racy file's size. The untouched row
        // should keep its timestamps, even when it shares the index second.
        let timestamps = || -> Result<_> {
            let debug = git(root, &["ls-files", "--debug", "d1/file"])?.stdout;
            Ok(debug
                .split(|&b| b == b'\n')
                .take(3)
                .map(<[u8]>::to_vec)
                .collect::<Vec<_>>())
        };
        let prior = timestamps()?;
        let merge = measure(root, MERGE)?;
        assert_eq!(timestamps()?, prior);
        let commit = measure(root, COMMIT)?;
        assert_eq!(git(root, &["rev-parse", "HEAD^{tree}"])?.stdout, target);
        assert_eq!(
            git(root, &["rev-parse", "HEAD^2"])?.stdout,
            git(root, &["rev-parse", "main"])?.stdout
        );
        assert_eq!(commit.odb_blob_reads, 0, "{commit:?}");
        assert_eq!(commit.header_lookups, n);
        assert!(commit.odb_tree_reads <= 4 && commit.tree_builds <= 2 && commit.tree_writes <= 2);
        git(root, &["reset", "--hard", "HEAD^1"])?;
        let pull = measure(root, &["pull", "--ff-only", "origin", "main"])?;
        assert_eq!(git(root, &["write-tree"])?.stdout, target);
        assert_eq!(fs::read(root.join("d0/file"))?, b"advanced\n");
        for w in [merge, pull] {
            assert!((n - 1..=n + 2).contains(&w.header_lookups), "{w:?}");
            assert!(
                w.pack_headers <= 2 * n && w.loose_header_probes == 0,
                "{w:?}"
            );
        }
        for w in [checkout, merge, pull] {
            assert!(
                (1..=10).contains(&w.odb_tree_reads) && w.odb_blob_reads <= 6,
                "{w:?}"
            );
            assert!(w.tree_builds <= 2 && w.tree_writes == 0, "{w:?}");
        }
    }
    Ok(())
}

#[test]
fn resolution_checks_all_staged_kinds_before_publication() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fixture(root, 4)?;
    measure(root, MERGE)?;
    let head = git(root, &["rev-parse", "HEAD"])?.stdout;
    let marker = fs::read(root.join(".git/MERGE_HEAD"))?;
    for bad in [
        "1111111111111111111111111111111111111111",
        std::str::from_utf8(&head)?.trim(),
    ] {
        git(
            root,
            &["update-index", "--cacheinfo", "100644", bad, "d2/file"],
        )?;
        let index = fs::read(root.join(".git/index"))?;
        assert!(!run(root, COMMIT)?.status.success());
        assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, head);
        assert_eq!(fs::read(root.join(".git/MERGE_HEAD"))?, marker);
        assert_eq!(fs::read(root.join(".git/index"))?, index);
    }
    fs::write(root.join("d2/file"), "loose resolution\n")?;
    git(root, &["add", "d2/file"])?;
    let tree = git(root, &["write-tree"])?.stdout;
    let work = measure(root, COMMIT)?;
    assert_eq!(work.odb_blob_reads, 0);
    assert_eq!(git(root, &["rev-parse", "HEAD^{tree}"])?.stdout, tree);
    git(root, &["fsck", "--strict"])?;
    Ok(())
}

#[test]
fn orca_scale_commit() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    git(root, &["init", "-qb", "main"])?;
    // No worktree materialization. Exercise both wide indexes and repeated IDs.
    let mut stream = tempfile::tempfile()?;
    let unique = 11_851;
    for i in 1..=unique {
        writeln!(stream, "blob\nmark :{i}\ndata 5\n{i:05}")?;
    }
    writeln!(
        stream,
        "commit refs/heads/main\ncommitter Test <test@example.invalid> 1700000000 +0000\ndata 4\nbase"
    )?;
    for i in 0..47_404 {
        writeln!(stream, "M 100644 :{} d{}/f{i}", i % unique + 1, i / 100)?;
    }
    writeln!(stream, "\ndone")?;
    stream.rewind()?;
    assert!(
        git_command(root)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::from(stream))
            .status()?
            .success()
    );
    git(root, &["read-tree", "HEAD"])?;
    git(root, &["update-index", "--force-remove", "d0/f0"])?;
    let want = git(root, &["write-tree"])?.stdout;
    let w = measure(root, COMMIT)?;
    assert_eq!(w.odb_blob_reads, 0);
    assert_eq!(w.header_lookups, unique);
    assert!(w.pack_headers >= unique && w.pack_headers <= unique * 2);
    assert!(w.odb_tree_reads <= 4 && w.tree_writes <= 2, "{w:?}");
    assert_eq!(git(root, &["rev-parse", "HEAD^{tree}"])?.stdout, want);
    Ok(())
}

/// Stage after the stop so the merge itself never needs the large preimage.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn resolution_rss_excludes_staged_payload() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fixture(root, 2)?;
    measure(root, MERGE)?;
    fs::File::create(root.join("large"))?.set_len(64 * 1024 * 1024)?;
    git(root, &["add", "large"])?;
    let probe = r#"import resource, subprocess, sys
subprocess.run(sys.argv[1:], check=True, stdout=subprocess.DEVNULL)
print(resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss // (1024 if sys.platform == 'darwin' else 1))"#;
    let output = isolated(root, "python3")
        .args(["-c", probe])
        .arg(env!("CARGO_BIN_EXE_rgit"))
        .args(COMMIT)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let kib = std::str::from_utf8(&output.stdout)?.trim().parse::<u64>()?;
    eprintln!("post-merge commit peak {kib} KiB");
    assert!((1..64 * 1024).contains(&kib), "{kib} KiB");
    assert_eq!(
        git(root, &["cat-file", "-s", "HEAD:large"])?.stdout,
        b"67108864\n"
    );
    Ok(())
}

#[test]
fn add_retains_untouched_cache_tree_across_two_edits() -> Result {
    for n in [10, 100] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fixture(root, n)?;
        git(root, &["write-tree"])?;
        let unchanged = git(root, &["rev-parse", "HEAD:d9"])?.stdout;
        let oid = (0..40)
            .step_by(2)
            .map(|i| {
                u8::from_str_radix(std::str::from_utf8(&unchanged[i..i + 2])?, 16)
                    .map_err(Into::into)
            })
            .collect::<Result<Vec<_>>>()?;
        for i in 0..2 {
            let path = format!("d{i}/file");
            fs::write(root.join(&path), format!("changed {i}\n"))?;
            let work = measure(root, &["add", &path])?;
            assert_eq!(work.add_candidates, 1);
            let image = fs::read(root.join(".git/index"))?;
            let mut untouched = b"d9\0".to_vec();
            untouched.extend_from_slice(b"1 0\n");
            untouched.extend_from_slice(&oid);
            assert!(image.windows(untouched.len()).any(|w| w == untouched));
            let invalid = format!("d{i}\0-1 0\n");
            assert!(
                image
                    .windows(invalid.len())
                    .any(|w| w == invalid.as_bytes())
            );
        }
        let expected = git(root, &["write-tree"])?.stdout;
        let work = measure(root, COMMIT)?;
        assert_eq!(work.header_lookups, n);
        assert_eq!(work.odb_blob_reads, 0);
        assert!(work.tree_writes <= 3);
        assert_eq!(git(root, &["rev-parse", "HEAD^{tree}"])?.stdout, expected);
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn narrow_add_bounds_rss_on_long_index_paths() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    fs::write(root.join("file"), b"original")?;
    git(root, &["add", "file"])?;
    let id = String::from_utf8(git(root, &["rev-parse", ":file"])?.stdout)?;
    let mut rows = tempfile::tempfile()?;
    let prefix = "link".repeat(40);
    for i in 0..32_768 {
        writeln!(rows, "100644 {}\t{prefix}/{i}", id.trim())?;
    }
    rows.rewind()?;
    assert!(
        git_command(root)
            .args(["update-index", "--index-info"])
            .stdin(Stdio::from(rows))
            .status()?
            .success()
    );
    fs::write(root.join("file"), b"updated")?;
    let probe = r#"import resource, subprocess, sys
subprocess.run(sys.argv[1:], check=True)
print(resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss // (1024 if sys.platform == 'darwin' else 1))"#;
    let output = isolated(root, "python3")
        .args(["-c", probe])
        .arg(env!("CARGO_BIN_EXE_rgit"))
        .args(["add", "file"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let kib = std::str::from_utf8(&output.stdout)?.trim().parse::<u64>()?;
    assert!((1..64 * 1024).contains(&kib), "narrow add peak {kib} KiB");
    assert_eq!(git(root, &["show", ":file"])?.stdout, b"updated");
    Ok(())
}
