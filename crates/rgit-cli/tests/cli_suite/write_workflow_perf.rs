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
        assert_eq!(commit.header_lookups, n);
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
    fs::write(root.join("delta"), "small")?;
    git(root, &["add", "delta"])?;
    git(root, &["commit", "-qm", "increment"])?;
    let fetch = ["fetch", "origin"];
    let fetched = measured_work(&root.join("fetcher"), &fetch)?;
    let pushed = measured_work(root, &["push", "./receiver", "HEAD:refs/heads/main"])?;
    for work in [fetched, pushed] {
        // Check the incoming pack once, without rehashing the existing pack.
        assert_eq!(work.pack_verifies, 1, "{work:?}");
        assert!((1..1024).contains(&work.pack_verify_bytes), "{work:?}");
        assert_eq!(work.streamed_blob_bytes, 1024 * 1024, "{work:?}");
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
    #[cfg(windows)]
    {
        let mut permissions = fs::metadata(&pack)?.permissions();
        permissions.set_readonly(false);
        fs::set_permissions(&pack, permissions)?;
    }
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
    assert!((1..mib * 1024).contains(&kib), "{kib} KiB");
    Ok(())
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
    assert_bounded_rss(root, &["add", "file"])?;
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
        git(root, &["rev-parse", &format!(":{prefix}/32767")])?.stdout,
        id.as_bytes()
    );
    assert_eq!(git(root, &["show", ":file"])?.stdout, b"again");
    Ok(())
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
    use rgit_core::store::odb::{odb_perf_counters, reset_odb_perf_counters};
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    git(root, &["init", "-qb", "main"])?;
    // Keep the compressed record larger than the ordinary 16 MiB window
    // cache without requiring random data or an expensive deflate pass.
    const MIB: usize = 1024 * 1024;
    fs::File::create(root.join("large"))?.set_len((24 * MIB) as u64)?;
    git(root, &["add", "large"])?;
    git(root, &["commit", "-qm", "common"])?;
    git(root, &["-c", "pack.compression=0", "repack", "-adq"])?;
    git(root, &["clone", "-n", "-q", ".", "fetcher"])?;
    git(root, &["clone", "--bare", "-q", ".", "receiver"])?;
    for round in 0..2 {
        git(root, &["commit", "--allow-empty", "-qm", "tip"])?;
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
                assert_eq!(work.streamed_blob_bytes, 24 * MIB);
                let bytes = odb_perf_counters().pack_window_bytes;
                assert!(
                    (24 * MIB..30 * MIB).contains(&bytes),
                    "{args:?} read {bytes}"
                );
            } else {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    // Ubuntu's debug CLI peaks near 43 MiB even for the
                    // compressed streaming fixture. Leave less headroom
                    // than the 16 MiB window cache this test guards against.
                    let limit = if cfg!(all(target_os = "linux", debug_assertions)) {
                        52
                    } else {
                        32
                    };
                    assert_rss_below(&cwd, args, limit)?;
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
    Ok(())
}
