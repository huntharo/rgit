//! Execute complete commands and bound anchored I/O and record visits.
//! C Git prepares the fixtures and supplies the independent output oracle.
use crate::support::{Result, git, uncached_index};
use crate::wave6_support::{Driver, init, success};
use rgit_core::diff_plumbing::{WorktreeIoCounts, measure_worktree_io};
use rgit_core::reftable::take_record_visits;
use rgit_core::store::{
    HotpathCounters, hotpath_counters,
    odb::{OdbPerfCounters, odb_perf_counters, reset_odb_perf_counters},
    reset_hotpath_counters,
};
use std::{fs, path::Path};

#[derive(Debug)]
struct Work {
    io: WorktreeIoCounts,
    hot: HotpathCounters,
    odb: OdbPerfCounters,
    refs: usize,
}

impl Work {
    fn calls(&self) -> usize {
        self.io.dir_opens + self.io.lstats + self.io.file_opens + self.io.file_reads
    }
}

fn measure(root: &Path, args: &[&str], input: &[u8], expected: &[u8]) -> Work {
    reset_hotpath_counters();
    reset_odb_perf_counters();
    take_record_visits();
    let (result, io) = measure_worktree_io(|| {
        rgit_cli::run_in_process(rgit_cli::RunRequest {
            cwd: root.to_owned(),
            args: args.iter().map(Into::into).collect(),
            env: vec![
                ("GIT_CONFIG_NOSYSTEM".into(), Some("1".into())),
                (
                    "GIT_CONFIG_GLOBAL".into(),
                    Some(root.join("no-global-config").into_os_string()),
                ),
                ("GIT_AUTHOR_NAME".into(), Some("Test".into())),
                (
                    "GIT_AUTHOR_EMAIL".into(),
                    Some("test@example.invalid".into()),
                ),
                ("GIT_COMMITTER_NAME".into(), Some("Test".into())),
                (
                    "GIT_COMMITTER_EMAIL".into(),
                    Some("test@example.invalid".into()),
                ),
            ],
            stdin: input.to_vec(),
        })
    });
    assert_eq!(
        result.status_code,
        0,
        "{args:?} {}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(result.stdout, expected, "{args:?}");
    Work {
        io,
        hot: hotpath_counters(),
        odb: odb_perf_counters(),
        refs: take_record_visits(),
    }
}

fn compare(root: &Path, args: &[&str]) -> Result<Work> {
    Ok(measure(root, args, b"", &git(root, args)?.stdout))
}

fn ladder(name: &str, samples: &[usize]) {
    eprintln!("{name} {samples:?}");
    assert_eq!(samples.len(), 3);
    assert!(samples.iter().all(|&work| work > 0), "{name} {samples:?}");
    for pair in samples.windows(2) {
        assert!(pair[1] <= 3 * pair[0], "{name} {samples:?}");
    }
    assert!(samples[2] <= 6 * samples[0], "{name} {samples:?}");
}

#[test]
fn worktree_and_index() -> Result {
    let mut clean = Vec::new();
    let mut status = Vec::new();
    let mut listings = Vec::new();
    let mut trees = Vec::new();
    for n in [32, 64, 128] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        init(root, "sha1", "files")?;
        fs::write(root.join(".gitignore"), "target/\n!target/keep\n")?;
        for i in 0..n {
            let dir = root.join(format!("src/d{}", i / 8));
            fs::create_dir_all(&dir)?;
            fs::write(dir.join(format!("f{i}")), format!("row {i}"))?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "files"])?;
        fs::write(root.join("extra"), "untracked")?;
        let before = compare(root, &["clean", "-nd"])?;
        let target = root.join("target");
        fs::create_dir_all(target.join("out"))?;
        fs::write(target.join("keep"), "hidden")?;
        for i in 0..n {
            fs::write(target.join(format!("out/{i}")), "ignored")?;
        }
        let after = compare(root, &["clean", "-nd"])?;
        assert_eq!(after.io.dir_opens, before.io.dir_opens, "{after:?}");
        clean.push(after.calls());
        let args = ["status", "--porcelain"];
        let expected = git(root, &args)?.stdout;
        // A second boundary during staging would send only some rows
        // through the stat path. Make every tracked mtime older than the
        // index, without sleeping or depending on filesystem precision.
        let index = fs::File::options()
            .write(true)
            .open(root.join(".git/index"))?;
        index.set_modified(index.metadata()?.modified()? + std::time::Duration::from_secs(2))?;
        drop(index);
        status.push(measure(root, &args, b"", &expected).calls());
        let listed = compare(root, &["ls-files"])?;
        assert!(listed.calls() < 128, "{listed:?}");
        listings.push(listed.calls());
        uncached_index(root)?;
        let expected = git(root, &["rev-parse", "HEAD^{tree}"])?.stdout;
        let tree = measure(root, &["write-tree"], b"", &expected);
        assert_eq!(tree.hot.tree_hashes, n / 8 + 2);
        assert_eq!(tree.hot.commit_blob_candidates, n + 2);
        trees.push(tree.calls() + tree.hot.tree_hashes + tree.hot.commit_blob_candidates);
    }
    ladder("clean", &clean);
    ladder("status", &status);
    ladder("ls-files", &listings);
    ladder("write-tree", &trees);
    Ok(())
}

#[test]
fn excluded_tracked_parent_and_visible_negation() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    init(root, "sha1", "files")?;
    fs::write(
        root.join(".gitignore"),
        "target/\n!target/keep\nvisible/*\n!visible/nested/\n",
    )?;
    fs::create_dir_all(root.join("visible/nested"))?;
    fs::write(root.join("visible/nested/.gitignore"), "*\n!remove\n")?;
    fs::write(root.join("visible/nested/remove"), "visible")?;
    fs::write(root.join("visible/nested/retain"), "ignored")?;
    fs::create_dir_all(root.join("target/sub"))?;
    fs::write(root.join("target/sub/tracked"), "tracked")?;
    fs::write(root.join("target/keep"), "ignored")?;
    git(root, &["add", "-f", ".gitignore", "target/sub/tracked"])?;
    let normal = compare(root, &["clean", "-nd"])?;
    for flag in ["-n", "-ndx", "-ndX"] {
        compare(root, &["clean", flag])?;
    }
    // On case-sensitive Linux the alias check needs no tracked-parent
    // opens. A pre-pruning walk would open both target and target/sub.
    if cfg!(target_os = "linux") {
        let away = tempfile::tempdir_in(root.parent().ok_or("temp parent")?)?;
        let path = away.path().join("target");
        fs::rename(root.join("target"), &path)?;
        let absent = compare(root, &["clean", "-nd"])?;
        fs::rename(path, root.join("target"))?;
        assert_eq!(normal.io.dir_opens, absent.io.dir_opens, "{normal:?}");
    }
    let expected = git(root, &["clean", "-nd"])?.stdout;
    assert_eq!(expected, b"Would remove visible/nested/remove\n");
    measure(
        root,
        &["clean", "-fd"],
        b"",
        b"Removing visible/nested/remove\n",
    );
    assert!(root.join("target/sub/tracked").is_file());
    assert!(root.join("target/keep").is_file());
    assert!(root.join("visible/nested/retain").is_file());
    assert!(!root.join("visible/nested/remove").exists());
    Ok(())
}

#[test]
fn reftable_listing_and_batch() -> Result {
    let mut scans = Vec::new();
    let mut batches = Vec::new();
    for n in [250, 500, 1000] {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        if !init(root, "sha1", "reftable")? {
            return Ok(());
        }
        let old = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
        let old = old.trim();
        let create: String = (0..4 * n)
            .map(|i| format!("create refs/heads/b{i:05} {old}\n"))
            .collect();
        success(
            Driver::Git,
            root,
            &["update-ref", "--stdin"],
            create.as_bytes(),
        )?;
        git(root, &["pack-refs", "--all"])?;
        let scan = compare(root, &["rev-list", "--all", "--count"])?;
        assert!(scan.refs >= 4 * n && scan.refs < 16 * n, "{scan:?}");
        assert!(scan.hot.object_reads < 32, "{scan:?}");
        scans.push(scan.refs);
        git(root, &["commit", "--allow-empty", "-qm", "next"])?;
        let new = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
        let new = new.trim();
        let update: String = (0..n)
            .map(|i| format!("update refs/heads/b{i:05} {new} {old}\n"))
            .collect();
        let batch = measure(root, &["update-ref", "--stdin"], update.as_bytes(), b"");
        assert!(batch.refs >= 4 * n && batch.refs <= 64 * n, "{batch:?}");
        assert!(batch.calls() < 256, "{batch:?}");
        batches.push(batch.refs);
        let expected: String = (0..4 * n)
            .map(|i| format!("{} refs/heads/b{i:05}\n", if i < n { new } else { old }))
            .collect();
        let actual = git(root, &["show-ref", "--heads"])?.stdout;
        assert_eq!(
            actual,
            format!("{expected}{new} refs/heads/main\n").as_bytes()
        );
    }
    ladder("rev-list", &scans);
    ladder("update-ref", &batches);
    Ok(())
}

#[test]
fn alternating_branch_tips_are_read_once_per_walk() -> Result {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    if !init(root, "sha1", "reftable")? {
        return Ok(());
    }
    git(root, &["commit", "--allow-empty", "-qm", "next"])?;
    let create: String = (0..256)
        .map(|i| format!("create refs/heads/t{i:04} HEAD~{}\n", i % 2))
        .collect();
    success(
        Driver::Git,
        root,
        &["update-ref", "--stdin"],
        create.as_bytes(),
    )?;
    let walk = compare(root, &["rev-list", "--all", "--count"])?;
    assert!(
        walk.hot.object_reads < 32 && walk.io.file_opens < 96,
        "{walk:?}"
    );
    Ok(())
}

#[test]
fn packed_headers_and_inventory() -> Result {
    for hash in ["sha1", "sha256"] {
        let mut headers = Vec::new();
        let mut inventory = Vec::new();
        for n in [24, 48, 96] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            init(root, hash, "files")?;
            for i in 0..n {
                fs::write(
                    root.join(format!("file{i:03}")),
                    format!("{}\n{i}", "common payload".repeat(400)),
                )?;
            }
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", "similar blobs"])?;
            git(root, &["repack", "-adq", "--depth=8"])?;
            let mut ids = git(
                root,
                &["rev-list", "--objects", "--no-object-names", "HEAD"],
            )?
            .stdout;
            fs::write(root.join("loose"), "loose")?;
            ids.extend(git(root, &["hash-object", "-w", "loose"])?.stdout);
            let args = ["cat-file", "--batch-check"];
            let expected = success(Driver::Git, root, &args, &ids)?;
            let batch = measure(root, &args, &ids, &expected);
            assert_eq!(batch.hot.header_lookups, n + 6);
            assert!(
                batch.hot.pack_headers >= n && batch.hot.pack_headers <= 3 * n,
                "{batch:?}"
            );
            assert!(batch.hot.delta_header_bytes > 0, "{batch:?}");
            assert_eq!(
                batch.hot.pack_record_reads + batch.hot.object_reads + batch.odb.delta_applies,
                0
            );
            assert_eq!(batch.odb.point_crc_reads, 0);
            assert!(batch.odb.pack_idx_searches >= n && batch.odb.pack_idx_searches <= 3 * n);
            headers.push(batch.hot.pack_headers + batch.odb.pack_idx_searches);
            let count = compare(root, &["count-objects", "-v"])?;
            assert_eq!(
                count.hot.pack_record_reads + count.hot.pack_verifies + count.odb.pack_index_rows,
                0
            );
            inventory.push(count.calls());
        }
        ladder("cat-file", &headers);
        ladder("count-objects", &inventory);
    }
    Ok(())
}

#[test]
fn history_and_interchange() -> Result {
    use std::fmt::Write;
    let mut exports = Vec::new();
    let mut walks = Vec::new();
    let mut cherries = Vec::new();
    let mut bundles = Vec::new();
    for n in [8, 16, 32] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        init(root, "sha1", "files")?;
        let mut stream = String::new();
        for i in 0..n {
            let data = format!("value {i}\n");
            writeln!(
                stream,
                "commit refs/heads/main\ncommitter Test <test@example.invalid> {} +0000\ndata 5\nnext",
                1700000000 + i
            )?;
            if i == 0 {
                writeln!(stream, "from refs/heads/main^0")?;
            }
            writeln!(stream, "M 100644 inline file\ndata {}\n{data}", data.len())?;
        }
        success(
            Driver::Git,
            root,
            &["fast-import", "--quiet"],
            stream.as_bytes(),
        )?;
        let base = format!("HEAD~{n}");
        let range = format!("{base}..HEAD");
        let cost = |work: Work| work.calls() + work.hot.object_reads + work.hot.pack_record_reads;
        exports.push(cost(compare(root, &["fast-export", &range])?));
        walks.push(cost(compare(
            root,
            &["rev-list", "--objects", "-n", "500", "HEAD"],
        )?));
        cherries.push(cost(compare(root, &["cherry", &base, "HEAD"])?));
        bundles.push(cost(measure(
            root,
            &["bundle", "create", "range.bundle", &range],
            b"",
            b"",
        )));
        git(root, &["bundle", "verify", "range.bundle"])?;
        assert_eq!(
            git(root, &["bundle", "list-heads", "range.bundle"])?.stdout,
            git(root, &["show-ref", "--head"])?
                .stdout
                .split_inclusive(|&c| c == b'\n')
                .next()
                .ok_or("missing HEAD")?
        );
    }
    ladder("fast-export", &exports);
    ladder("rev-list --objects", &walks);
    ladder("cherry", &cherries);
    ladder("bundle create", &bundles);
    Ok(())
}
