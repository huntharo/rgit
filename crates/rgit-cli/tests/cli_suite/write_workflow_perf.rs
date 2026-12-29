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
    let work = measured_work(root, args)?;
    assert_eq!(work.pack_verifies, 0);
    Ok(work)
}

fn measured_work(root: &Path, args: &[&str]) -> Result<HotpathCounters> {
    let output = run(root, args)?;
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let w = hotpath_counters();
    eprintln!("{args:?} {w:?}");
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
        // Trees named by the index and present in the store vouch for their
        // blobs, so the cost does not grow with the repository.
        assert_eq!(commit.header_lookups, 0, "{n} files");
        assert!(commit.odb_tree_reads <= 4 && commit.tree_builds <= 2 && commit.tree_writes <= 2);
        git(root, &["reset", "--hard", "HEAD^1"])?;
        let pull = measure(root, &["pull", "--ff-only", "origin", "main"])?;
        assert_eq!(git(root, &["write-tree"])?.stdout, target);
        assert_eq!(fs::read(root.join("d0/file"))?, b"advanced\n");
        for w in [merge, pull] {
            assert!(w.header_lookups <= 2, "{w:?}");
            assert!(w.pack_headers <= 4 && w.loose_header_probes == 0, "{w:?}");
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
    let hit = measure(root, COMMIT)?;
    assert_eq!(git(root, &["rev-parse", "HEAD^{tree}"])?.stdout, want);
    assert_eq!(hit.commit_blob_candidates, 99);
    git(root, &["reset", "--soft", "HEAD^"])?;
    crate::support::uncached_index(root)?;
    let w = measure(root, COMMIT)?;
    assert_eq!(w.odb_blob_reads, 0);
    assert_eq!(w.commit_blob_candidates, 47_403);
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
    assert_bounded_rss(root, COMMIT)?;
    assert_eq!(
        git(root, &["cat-file", "-s", "HEAD:large"])?.stdout,
        b"67108864\n"
    );
    Ok(())
}

#[test]
fn nearby_fork_ignores_history_and_unrelated_refs() -> Result {
    for n in [32, 64, 128] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        git(root, &["init", "-qb", "main"])?;
        let mut stream = tempfile::tempfile()?;
        for i in 1..=n {
            writeln!(
                stream,
                "commit refs/heads/main\nmark :{i}\ncommitter Test <test@example.invalid> 1700000000 +0000\ndata 5\n{i:05}"
            )?;
            if i == 1 {
                for j in 0..n {
                    writeln!(stream, "M 100644 inline dir{j}/f\ndata 5\n{j:05}")?;
                }
            }
            writeln!(stream, "\nreset refs/remotes/upstream/old{i}\nfrom :{i}\n")?;
        }
        for (branch, path) in [("left", "dir0/f"), ("right", "dir1/f")] {
            writeln!(
                stream,
                "commit refs/heads/{branch}\ncommitter Test <test@example.invalid> 1700000001 +0000\ndata 4\nedit\nfrom :{n}\nM 100644 inline {path}\ndata 4\nedit\n"
            )?;
        }
        writeln!(stream, "done")?;
        stream.rewind()?;
        assert!(
            git_command(root)
                .args(["fast-import", "--quiet"])
                .stdin(Stdio::from(stream))
                .status()?
                .success()
        );
        git(root, &["repack", "-adq"])?;
        git(root, &["reset", "--hard"])?;
        let remote = tempfile::tempdir()?;
        let url = remote.path().to_str().ok_or("non-UTF8 path")?;
        git(root, &["clone", "--mirror", ".", url])?;
        git(root, &["remote", "add", "origin", url])?;
        for branch in ["left", "right", "main"] {
            git(
                root,
                &[
                    "update-ref",
                    &format!("refs/remotes/origin/{branch}"),
                    branch,
                ],
            )?;
        }
        fs::write(root.join("dir2/f"), "local edit")?;
        let pull = measure(root, &["pull", "--ff-only", "origin", "right"])?;
        assert_eq!(
            git(root, &["rev-parse", "HEAD"])?.stdout,
            git(root, &["rev-parse", "right"])?.stdout
        );
        let checkout = measure(root, &["checkout", "--detach", "left"])?;
        let merge = measure(root, &["merge", "--no-ff", "--no-commit", "right"])?;
        for path in ["dir0/f", "dir1/f"] {
            assert_eq!(fs::read(root.join(path))?, b"edit");
        }
        assert_eq!(fs::read(root.join("dir2/f"))?, b"local edit");
        for work in [merge, checkout, pull] {
            assert!(work.odb_commit_reads < 24, "{work:?}");
            assert!(
                work.odb_tree_reads < 16 && work.odb_blob_reads < 12,
                "{work:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn incremental_transfer_streams_and_authenticates_common_blobs() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    fs::write(root.join("payload"), vec![b'x'; 1024 * 1024])?;
    git(root, &["add", "payload"])?;
    git(root, &["commit", "-qm", "common"])?;
    git(root, &["repack", "-adq"])?;
    git(
        root,
        &["clone", "--bare", "-q", "--no-hardlinks", ".", "receiver"],
    )?;
    for name in ["fetcher", "broken"] {
        git(root, &["clone", "-q", "--no-hardlinks", ".", name])?;
    }
    // The payload moves, so the published tip no longer holds it in place
    // and each receiver must authenticate its own copy (PWR-919).
    fs::write(root.join("delta"), "small")?;
    git(root, &["mv", "payload", "moved"])?;
    git(root, &["add", "delta"])?;
    git(root, &["commit", "-qm", "increment"])?;
    let fetch = ["fetch", "origin"];
    let push = ["push", "./receiver", "HEAD:refs/heads/main"];
    let fetched = measured_work(&root.join("fetcher"), &fetch)?;
    let pushed = measured_work(root, &push)?;
    for work in [fetched, pushed] {
        // Check the incoming pack once, without rehashing the existing pack.
        assert_eq!(work.pack_verifies, 1, "{work:?}");
        assert!((1..1024).contains(&work.pack_verify_bytes), "{work:?}");
        assert_eq!(work.streamed_blob_bytes, 1024 * 1024, "{work:?}");
    }
    // An entry the published tip already holds in place is not read again.
    fs::write(root.join("delta"), "smaller")?;
    git(root, &["commit", "-qam", "in place"])?;
    for work in [
        measured_work(&root.join("fetcher"), &fetch)?,
        measured_work(root, &push)?,
    ] {
        assert_eq!(work.streamed_blob_bytes, 0, "{work:?}");
    }
    let broken = root.join("broken");
    let pack_dir = broken.join(".git/objects/pack");
    let pack = fs::read_dir(pack_dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|ext| ext == "pack"))
        .ok_or("missing pack")?;
    let index = pack.with_extension("idx");
    let records = git(
        &broken,
        &["verify-pack", "-v", index.to_str().ok_or("pack name")?],
    )?;
    let offset = std::str::from_utf8(&records.stdout)?
        .lines()
        .find(|line| line.split_whitespace().nth(1) == Some("blob"))
        .and_then(|line| line.split_whitespace().nth(4))
        .ok_or("missing blob")?
        .parse::<usize>()?;
    let mut data = fs::read(&pack)?;
    data[offset + 24] ^= 1;
    let replacement = broken.join("corrupt");
    fs::write(&replacement, data)?;
    // Windows requires a writable destination to replace the read-only pack.
    #[cfg(windows)]
    fs::set_permissions(&pack, fs::metadata(&replacement)?.permissions())?;
    fs::rename(replacement, pack)?;
    let tip = || -> Result<_> { Ok(git(&broken, &["rev-parse", "origin/main"])?.stdout) };
    let old = tip()?;
    assert!(!run(&broken, &fetch)?.status.success());
    assert_eq!(tip()?, old);
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn assert_bounded_rss(root: &Path, args: &[&str]) -> Result {
    assert_rss_below(root, args, 64)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn assert_rss_below(root: &Path, args: &[&str], mib: u64) -> Result {
    let kib = peak_rss_kib(root, args)?;
    assert!((1..mib * 1024).contains(&kib), "{kib} KiB");
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn peak_rss_kib(root: &Path, args: &[&str]) -> Result<u64> {
    let probe = r#"import resource, subprocess, sys
subprocess.run(sys.argv[1:], check=True, stdout=subprocess.DEVNULL)
print(resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss // (1024 if sys.platform == 'darwin' else 1))"#;
    let output = isolated(root, "python3")
        .args(["-c", probe])
        .arg(env!("CARGO_BIN_EXE_rgit"))
        .args(args)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let kib = std::str::from_utf8(&output.stdout)?.trim().parse::<u64>()?;
    eprintln!("{args:?} peak {kib} KiB");
    Ok(kib)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn incremental_rss_excludes_common_payload() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    fs::File::create(root.join("large"))?.set_len(64 * 1024 * 1024)?;
    git(root, &["add", "large"])?;
    git(root, &["commit", "-qm", "common"])?;
    git(root, &["repack", "-adq"])?;
    git(root, &["clone", "-n", "-q", ".", "fetcher"])?;
    git(root, &["clone", "--bare", "-q", ".", "receiver"])?;
    git(root, &["commit", "--allow-empty", "-qm", "tip"])?;
    assert_bounded_rss(&root.join("fetcher"), &["fetch", "origin"])?;
    assert_bounded_rss(root, &["push", "./receiver", "HEAD:refs/heads/main"])?;
    for (dir, reference) in [("fetcher", "origin/main"), ("receiver", "main")] {
        assert_eq!(
            git(&root.join(dir), &["rev-parse", reference])?.stdout,
            git(root, &["rev-parse", "HEAD"])?.stdout
        );
    }
    Ok(())
}

/// Staging holds neither the batch nor a decoded packed copy of a large file.
/// All blobs together are 40 MiB. The same files are then staged again
/// after an edit and a repack, as a commit touching big assets does.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn staging_large_files_has_bounded_memory() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    let mut state = 1u32;
    let mut noise = |len: usize| -> Vec<u8> {
        (0..len)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                b'a' + ((state >> 24) % 26) as u8
            })
            .collect()
    };
    for i in 0..10 {
        fs::write(root.join(format!("large{i}")), noise(4 * 1024 * 1024))?;
    }
    assert_rss_below(root, &["add", "."], 56)?;
    git(root, &["commit", "-qm", "base"])?;
    git(root, &["repack", "-adq"])?;
    // Same content, but with timestamps that force a read of every file.
    for i in 0..10 {
        let path = root.join(format!("large{i}"));
        let mut data = fs::read(&path)?;
        if i % 2 == 0 {
            data.extend_from_slice(b"edited\n");
        }
        fs::write(&path, data)?;
    }
    assert_rss_below(root, &["add", "."], 56)?;
    git(root, &["fsck", "--strict", "--no-dangling"])?;
    assert_eq!(
        git(root, &["diff-files", "--name-only"])?.stdout,
        Vec::<u8>::new()
    );
    Ok(())
}

#[test]
fn integration_rechecks_overlaps_and_abort_preserves_other_edits() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fixture(root, 4)?;
    git(root, &["clone", "--bare", ".", "upstream"])?;
    git(root, &["remote", "add", "origin", "./upstream"])?;
    git(root, &["fetch", "origin"])?;
    let original = git(root, &["rev-parse", "HEAD"])?.stdout;
    fs::write(root.join("d0/file"), "overlap")?;
    for args in [
        MERGE,
        &["pull", "--ff-only", "origin", "main"],
        &["checkout", "--detach", "main"],
    ] {
        let result = run(root, args)?;
        assert!(!result.status.success(), "{args:?}");
        assert_eq!(fs::read(root.join("d0/file"))?, b"overlap");
        assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, original);
        assert!(!root.join(".git/MERGE_HEAD").exists());
    }
    git(root, &["restore", "d0/file"])?;
    fs::write(root.join("d1/file"), "mine")?;
    measure(root, MERGE)?;
    measure(root, &["merge", "--abort"])?;
    assert_eq!(fs::read(root.join("d1/file"))?, b"mine");
    assert_eq!(fs::read(root.join("d0/file"))?, b"0\n");
    Ok(())
}

#[test]
fn multi_file_checkout_preserves_unrelated_edits_and_refuses_overlap() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    fixture(root, 17)?;
    for i in 0..16 {
        fs::write(root.join(format!("d{i}/file")), format!("new {i}\n"))?;
    }
    git(root, &["commit", "-qam", "many replacements"])?;
    git(root, &["checkout", "-q", "main"])?;
    let checkout = &["checkout", "--detach", "base"];
    fs::write(root.join("d15/file"), "overlap")?;
    assert!(!run(root, checkout)?.status.success());
    assert_eq!(fs::read(root.join("d0/file"))?, b"advanced\n");
    assert_eq!(fs::read(root.join("d15/file"))?, b"overlap");
    git(root, &["restore", "d15/file"])?;
    fs::write(root.join("d16/file"), "untouched")?;
    measure(root, checkout)?;
    for i in 0..16 {
        assert_eq!(
            fs::read_to_string(root.join(format!("d{i}/file")))?,
            format!("new {i}\n")
        );
    }
    assert_eq!(fs::read(root.join("d16/file"))?, b"untouched");
    assert_eq!(
        git(root, &["write-tree"])?.stdout,
        git(root, &["rev-parse", "base^{tree}"])?.stdout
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
            assert_eq!(work.add_merged_rows, 0);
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
        let cached = measure(root, COMMIT)?;
        assert_eq!(cached.header_lookups, 2);
        assert_eq!(git(root, &["rev-parse", "HEAD^{tree}"])?.stdout, expected);
        git(root, &["reset", "--soft", "HEAD^"])?;
        crate::support::uncached_index(root)?;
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
    // Linux debug builds can fault in several MiB more executable pages
    // as the binary warms up. Bracket the series with the same edit and
    // one unrelated row to separate that fixed cost from index growth.
    let control = || -> Result<u64> {
        if cfg!(all(target_os = "linux", debug_assertions)) {
            Ok(long_path_rss(1)?.0)
        } else {
            Ok(32 * 1024)
        }
    };
    let before = control()?;
    let mut samples = Vec::new();
    for n in [8192, 16384, 32768] {
        let (peak, image) = long_path_rss(n)?;
        samples.push((n, peak, image));
    }
    let fixed_kib = before.max(control()?);
    for (n, peak, image) in samples {
        let growth_kib = (2 * image).div_ceil(1 << 20) * 1024;
        assert!(
            peak < fixed_kib + growth_kib,
            "{n} paths: {peak} KiB, control {fixed_kib} KiB, two-image budget {growth_kib} KiB"
        );
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn long_path_rss(n: usize) -> Result<(u64, u64)> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    fs::write(root.join("file"), b"original")?;
    git(root, &["add", "file"])?;
    let id = String::from_utf8(git(root, &["rev-parse", ":file"])?.stdout)?;
    let mut rows = tempfile::tempfile()?;
    let prefix = "link".repeat(40);
    for i in 0..n {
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
    let image = fs::metadata(root.join(".git/index"))?.len();
    let peak = peak_rss_kib(root, &["add", "file"])?;
    assert!((1..64 * 1024).contains(&peak), "{n} paths: {peak} KiB");
    assert_eq!(git(root, &["show", ":file"])?.stdout, b"updated");
    // Repeat with a cache tree. Only the selected record needs encoding,
    // even if the first add and this one share an mtime second.
    git(root, &["write-tree"])?;
    fs::write(root.join("file"), b"again")?;
    let w = measure(root, &["add", "file"])?;
    assert_eq!(w.add_merged_rows, 0);
    assert_eq!(w.add_candidates, 1);
    assert_eq!(w.add_encoded_rows, 1);
    git(root, &["write-tree"])?;
    assert_eq!(
        git(root, &["rev-parse", &format!(":{prefix}/{}", n - 1)])?.stdout,
        id.as_bytes()
    );
    assert_eq!(git(root, &["show", ":file"])?.stdout, b"again");
    Ok((peak, image))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn add_streams_uncached_tracked_content() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    fs::File::create(root.join("wide"))?.set_len(80 * 1024 * 1024)?;
    let oid = String::from_utf8(git(root, &["hash-object", "-w", "wide"])?.stdout)?;
    // Zero stat fields force verification, regardless of filesystem timing.
    git(
        root,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "100644",
            oid.trim(),
            "wide",
        ],
    )?;
    assert_bounded_rss(root, &["add", "wide"])?;
    assert_eq!(git(root, &["rev-parse", ":wide"])?.stdout, oid.as_bytes());
    fs::File::create(root.join("wide"))?.set_len(1024 * 1024)?;
    let expected = git(root, &["hash-object", "wide"])?.stdout;
    measure(root, &["add", "wide"])?;
    assert_eq!(git(root, &["rev-parse", ":wide"])?.stdout, expected);
    git(root, &["fsck", "--strict"])?;
    Ok(())
}

#[test]
fn whole_add_uses_ordered_index() -> Result {
    for n in [10, 100] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fixture(root, n)?;
        fs::write(root.join("d0/file"), b"edit")?;
        fs::remove_file(root.join("d1/file"))?;
        fs::write(root.join("d1/new"), b"new")?;
        let w = measure(root, &["add", "-A", "-f"])?;
        assert_eq!(w.add_candidates, n + 1);
        assert_eq!(w.add_merged_rows, 0);
        let staged = git(root, &["write-tree"])?.stdout;
        git(root, &["read-tree", "HEAD"])?;
        git(root, &["add", "-A", "-f"])?;
        assert_eq!(git(root, &["write-tree"])?.stdout, staged);
    }
    Ok(())
}

#[test]
fn incremental_transfer_reads_common_record_once() -> Result {
    // The Linux debug image alone can move peak RSS by several MiB across
    // builds. Compare the same two operations at two payload sizes, keeping
    // the permitted growth below half the ordinary 16 MiB pack cache.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let small = common_record_transfer(1)?;
        let large = common_record_transfer(24)?;
        for ((op, base), peak) in ["fetch", "push"].into_iter().zip(small).zip(large) {
            assert!(
                peak < base + 8 * 1024,
                "{op} grew from {base} to {peak} KiB"
            );
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    common_record_transfer(24)?;
    Ok(())
}

fn common_record_transfer(payload_mib: usize) -> Result<[u64; 2]> {
    use rgit_core::store::odb::{odb_perf_counters, reset_odb_perf_counters};
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    // Keep the compressed record larger than the ordinary 16 MiB window
    // cache without requiring random data or an expensive deflate pass.
    const MIB: usize = 1024 * 1024;
    fs::File::create(root.join("large"))?.set_len((payload_mib * MIB) as u64)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mut peaks = [0; 2];
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let peaks = [0; 2];
    git(root, &["add", "large"])?;
    git(root, &["commit", "-qm", "common"])?;
    git(root, &["-c", "pack.compression=0", "repack", "-adq"])?;
    git(root, &["clone", "-n", "-q", ".", "fetcher"])?;
    git(root, &["clone", "--bare", "-q", ".", "receiver"])?;
    for round in 0..2 {
        // Each round moves the record, so the receiver must authenticate
        // the copy it already stores instead of accepting it in place.
        let (from, to) = if round == 0 {
            ("large", "moved")
        } else {
            ("moved", "large")
        };
        git(root, &["mv", from, to])?;
        git(root, &["commit", "-qm", "tip"])?;
        for (dir, args, reference) in [
            ("fetcher", &["fetch", "origin"][..], "origin/main"),
            (
                ".",
                &["push", "./receiver", "HEAD:refs/heads/main"][..],
                "main",
            ),
        ] {
            let cwd = root.join(dir);
            if round == 0 {
                reset_odb_perf_counters();
                let work = measured_work(&cwd, args)?;
                if payload_mib == 24 {
                    assert_eq!(work.streamed_blob_bytes, 24 * MIB);
                    let bytes = odb_perf_counters().pack_window_bytes;
                    assert!(
                        (24 * MIB..30 * MIB).contains(&bytes),
                        "{args:?} read {bytes}"
                    );
                }
            } else {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    let peak = peak_rss_kib(&cwd, args)?;
                    // A debug image alone holds about 31 MiB on macOS, more
                    // on Linux, and grows with the code. The caller's bound
                    // on growth is what catches a record read whole.
                    let limit = if cfg!(debug_assertions) { 64 } else { 32 };
                    assert!(
                        (1..limit * 1024).contains(&peak),
                        "{args:?} peak {peak} KiB"
                    );
                    peaks[usize::from(dir == ".")] = peak;
                }
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                measured_work(&cwd, args)?;
            }
            let dest = if dir == "." { "receiver" } else { dir };
            assert_eq!(
                git(&root.join(dest), &["rev-parse", reference])?.stdout,
                git(root, &["rev-parse", "HEAD"])?.stdout
            );
        }
    }
    Ok(peaks)
}

#[test]
fn narrow_stage_and_commit_scale_with_changed_paths() -> Result {
    for n in [32, 64, 128] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fixture(root, n)?;
        // Start with zero stat sizes so same-second smudging cannot
        // change the number of encoded records on faster machines.
        git(root, &["read-tree", "--empty"])?;
        git(root, &["read-tree", "HEAD"])?;
        git(root, &["write-tree"])?;
        fs::write(root.join("d0/file"), "next\n")?;
        let add = measure(root, &["add", "d0/file"])?;
        let commit = measure(root, COMMIT)?;
        assert_eq!(add.add_candidates, 1);
        assert_eq!(add.add_encoded_rows, 1, "{add:?}");
        assert_eq!(commit.commit_blob_candidates, 1, "{commit:?}");
        assert_eq!(commit.tree_builds, 2);
        assert_eq!(
            git(root, &["rev-parse", "HEAD^{tree}"])?.stdout,
            git(root, &["write-tree"])?.stdout
        );
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn staged_edits_match_independent_git_indexes() -> Result {
    let runs = std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(4);
    for format in ["sha1", "sha256"] {
        let actual = tempfile::tempdir()?;
        let oracle = tempfile::tempdir()?;
        let roots = [actual.path(), oracle.path()];
        for root in roots {
            git(
                root,
                &["init", "-qb", "main", &format!("--object-format={format}")],
            )?;
            for d in ["a", "a-", "a/b", "z"] {
                fs::create_dir_all(root.join(d))?;
                fs::write(root.join(d).join("base"), d)?;
            }
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", "base"])?;
            git(root, &["repack", "-adq"])?;
        }
        for seed in 0..runs {
            let mut x = (seed as u64).wrapping_add(0x9e3779b97f4a7c15);
            for step in 0..3 {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                let dir = ["a", "a-", "a/b", "z"][(x >> 32) as usize % 4];
                let leaf = ["base", "new", "new-file"][(x >> 48) as usize % 3];
                let path = format!("{dir}/{leaf}");
                for root in roots {
                    let file = root.join(&path);
                    if file.exists() && x & 2 == 0 {
                        fs::remove_file(file)?;
                    } else {
                        fs::write(file, format!("{seed}-{step}"))?;
                    }
                }
                let args = ["add", "--", &path];
                measure(actual.path(), &args)?;
                git(oracle.path(), &args)?;
                let staged = |root| git(root, &["ls-files", "-s", "-z"]).map(|o| o.stdout);
                assert_eq!(
                    staged(actual.path())?,
                    staged(oracle.path())?,
                    "{format} seed={seed} step={step} {path}"
                );
            }
            let want = git(oracle.path(), &["write-tree"])?.stdout;
            measure(actual.path(), &["commit", "--allow-empty", "-qm", "edit"])?;
            assert_eq!(
                git(actual.path(), &["rev-parse", "HEAD^{tree}"])?.stdout,
                want,
                "{format} seed={seed}"
            );
        }
        git(actual.path(), &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn stale_ids_and_missing_trees_do_not_cover_staged_edits() -> Result {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fixture(root, 8)?;
    git(root, &["write-tree"])?;
    // Simulate a client preserving a stale TREE with an omitted checksum.
    let index = root.join(".git/index");
    let mut image = fs::read(&index)?;
    let len = image.len();
    image[len - 20..].fill(0);
    image[12 + 40..12 + 60].fill(1);
    fs::write(&index, &image)?;
    let before = git(root, &["rev-parse", "HEAD"])?.stdout;
    assert!(!run(root, COMMIT)?.status.success());
    assert_eq!(git(root, &["rev-parse", "HEAD"])?.stdout, before);
    assert_eq!(fs::read(&index)?, image);
    git(root, &["read-tree", "--empty"])?;
    git(root, &["read-tree", "HEAD"])?;
    fs::write(root.join("d0/file"), "changed")?;
    git(root, &["add", "d0/file"])?;
    let tree = git(root, &["write-tree"])?.stdout;
    let tree_hex = std::str::from_utf8(&tree)?.trim();
    let object = root
        .join(".git/objects")
        .join(&tree_hex[..2])
        .join(&tree_hex[2..]);
    fs::remove_file(&object)?;
    let work = measure(root, COMMIT)?;
    assert_eq!(work.tree_writes, 1);
    assert!(object.exists());
    assert_eq!(git(root, &["rev-parse", "HEAD^{tree}"])?.stdout, tree);
    git(root, &["fsck", "--strict"])?;
    Ok(())
}
