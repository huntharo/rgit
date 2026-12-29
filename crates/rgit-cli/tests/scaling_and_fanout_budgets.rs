use crate::support::{Result, rgit};
use rgit_core::write::{CommitRequest, InitOptions, Signature, init};
use std::{fs, io::Write};

fn tracked(n: usize) -> Result<(tempfile::TempDir, rgit_core::ObjectId)> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let repo = init(root, &InitOptions::default())?;
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(root.join(".git/config"))?,
        "\n[rgit]\napfsGenCache = never"
    )?;
    fs::create_dir(root.join("d"))?;
    let blob = repo.write_blob(b"tracked\n")?;
    let mut rows = Vec::new();
    for i in 0..n {
        fs::write(root.join(format!("d/f{i:04}")), b"tracked\n")?;
        writeln!(rows, "100644 {blob}\td/f{i:04}")?;
    }
    repo.update_index_info(&rows, false)?;
    let identity = Signature {
        name: b"Tester".to_vec(),
        email: b"test@example.invalid".to_vec(),
        seconds: 1_700_000_000,
        offset_minutes: 0,
    };
    let commit = repo.commit(&CommitRequest {
        author: identity.clone(),
        committer: identity,
        message: b"files\n".to_vec(),
        allow_empty: false,
    })?;
    Ok((tmp, commit.id))
}

#[test]
fn graph_damage_is_visible_before_history_output() -> Result {
    let (tmp, _) = tracked(1)?;
    let root = tmp.path();
    let expected = rgit(root, &["rev-list", "HEAD"])?;
    assert!(expected.status.success() && !expected.stdout.is_empty());
    let info = root.join(".git/objects/info");
    fs::create_dir_all(&info)?;
    fs::write(info.join("commit-graph"), [0; 64])?;
    // REQ-DAG-933 preserves rev-list's object walk, with a diagnostic.
    let list = rgit(root, &["rev-list", "HEAD"])?;
    assert!(list.status.success());
    assert_eq!(list.stdout, expected.stdout);
    assert!(String::from_utf8_lossy(&list.stderr).contains("malformed commit-graph header"));
    let commands = [
        &["merge-base", "--is-ancestor", "HEAD", "HEAD"][..],
        &["log", "--", "d/f0000"],
    ];
    for args in commands {
        let out = rgit(root, args)?;
        assert!(
            !out.status.success() && out.stdout.is_empty(),
            "{args:?} {out:?}"
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("malformed commit-graph header"),
            "{out:?}"
        );
    }
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(root.join(".git/config"))?,
        "\n[core]\ncommitGraph = false"
    )?;
    for args in commands {
        let out = rgit(root, args)?;
        assert!(out.status.success(), "{out:?}");
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn tracked_status_and_diff_io() -> Result {
    let measure = |n: usize| -> Result<[[usize; 4]; 2]> {
        let (tmp, _) = tracked(n)?;
        let root = tmp.path();
        let mut counts = [[0; 4]; 2];
        for (row, args) in counts
            .iter_mut()
            .zip([["status", "--porcelain"], ["diff", "--name-only"]])
        {
            let out = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
                .current_dir(root)
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", root.join("empty"))
                .env("RGIT_TEST_COUNT_IO", "1")
                .output()?;
            assert!(out.status.success() && out.stdout.is_empty(), "{out:?}");
            for line in std::str::from_utf8(&out.stderr)?.lines() {
                if let Some(record) = line.strip_prefix("rgit-test-io ") {
                    let (op, _) = record.split_once(' ').ok_or("missing IO weight")?;
                    let slot = match op {
                        "lstat" => 0,
                        "open_read" => 1,
                        "sub" => 2,
                        "scan" => 3,
                        _ => continue,
                    };
                    row[slot] += 1;
                }
            }
        }
        Ok(counts)
    };
    let small = measure(10)?;
    let large = measure(100)?;
    eprintln!("status/diff [lstat,open,sub,scan] {small:?} -> {large:?}");
    for (a, b) in small.into_iter().zip(large) {
        assert!(a[1] >= 10 && b[1] >= 100);
        // A tracked-only diff can avoid directory scans entirely.
        if a[3] == 0 {
            assert_eq!(b[3], 0);
        }
        for i in 0..if a[3] == 0 { 3 } else { 4 } {
            assert!(a[i] > 0 && b[i] > 0 && b[i] <= 12 * a[i], "{a:?} -> {b:?}");
        }
        assert!(
            b[0] <= 350 && b[1] <= 150 && b[2] <= 50 && b[3] <= 32,
            "{b:?}"
        );
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn tracking_rows_share_packed_refs() -> Result {
    let (tmp, id) = tracked(1)?;
    let root = tmp.path();
    let config = fs::read_to_string(root.join(".git/config"))?;
    let work = |n| -> Result<usize> {
        let mut refs = String::new();
        let mut settings = config.clone();
        for i in 0..n {
            refs.push_str(&format!("{id} refs/heads/b{i:04}\n"));
            settings.push_str(&format!(
                "[branch \"b{i:04}\"]\nremote = .\nmerge = refs/heads/b{i:04}\n"
            ));
        }
        fs::write(root.join(".git/packed-refs"), refs)?;
        fs::write(root.join(".git/config"), settings)?;
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
            .current_dir(root)
            .args([
                "for-each-ref",
                "--format=%(upstream:trackshort)",
                "refs/heads/b*",
            ])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("empty"))
            .env("RGIT_TEST_COUNT_IO", "1")
            .output()?;
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"=\n".repeat(n));
        Ok(std::str::from_utf8(&out.stderr)?
            .matches("rgit-test-io open_read 1")
            .count())
    };
    let (small, large) = (work(10)?, work(100)?);
    eprintln!("tracking opens {small} -> {large}");
    assert!(
        small > 0 && large > 0 && large <= 2 * small,
        "{small} -> {large}"
    );
    Ok(())
}

#[cfg(debug_assertions)]
fn commit_io(root: &std::path::Path) -> Result<String> {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"))
        .current_dir(root)
        .args(["commit", "--allow-empty", "-q", "-m", "depth"])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("empty"))
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("RGIT_TEST_COUNT_IO", "1")
        .env("RGIT_TEST_COUNT_WRITE_IO", "1")
        .output()?;
    assert!(out.status.success(), "{out:?}");
    Ok(String::from_utf8(out.stderr)?)
}

#[cfg(debug_assertions)]
#[test]
fn commit_io_is_independent_of_history_and_loose_neighbors() -> Result {
    // One packed leaf, one tree and one parent at every depth. Populate
    // exactly the shard the staged lookup touches, keeping fanout fixed.
    let measure = |depth: usize| -> Result<[usize; 3]> {
        let files = [("file", "contents")];
        let parents: Vec<_> = (1..depth).collect();
        let mut commits = vec![("main", &[][..], &files[..])];
        commits.extend(parents.chunks(1).map(|p| ("main", p, &files[..])));
        let tmp = crate::merge_p0_matrix::history("sha1", &commits)?;
        let root = tmp.path();
        let blob = crate::support::git(root, &["rev-parse", "HEAD:file"])?;
        let shard = root
            .join(".git/objects")
            .join(std::str::from_utf8(&blob.stdout[..2])?);
        fs::create_dir_all(&shard)?;
        for i in 0..depth {
            // Unrelated object names must never need a payload read.
            fs::write(shard.join(format!("{i:038x}")), [])?;
        }
        let mut counts = [0; 3];
        for line in commit_io(root)?.lines() {
            if let Some(record) = line.strip_prefix("rgit-test-io ") {
                let (op, weight) = record.split_once(' ').ok_or("missing IO weight")?;
                let slot = match op {
                    "scan" => 0,
                    "open_read" => 1,
                    "lstat" => 2,
                    _ => continue,
                };
                counts[slot] += weight.parse::<usize>()?;
            }
        }
        Ok(counts)
    };
    // Stay above fast-import’s default small-pack unpack threshold.
    let work = [measure(128)?, measure(256)?, measure(512)?];
    eprintln!("commit [scan work, opens, stats] {work:?}");
    for counts in work {
        for (count, base) in counts.into_iter().zip(work[0]) {
            assert!(count > 0 && count <= base + 4, "{work:?}");
        }
    }
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
fn commit_batches_syncs_without_skipping_existing_loose_trees() -> Result {
    use crate::support::git;
    let tmp = crate::support::fixture("sha1")?;
    let root = tmp.path();
    // Unique child names keep all 50 trees distinct even with one blob.
    for i in 0..50 {
        let dir = root.join(format!("d{i}"));
        fs::create_dir(&dir)?;
        fs::write(dir.join(format!("f{i}")), "data")?;
    }
    // Aliases share d0's tree ID. The file-sync budget below counts IDs,
    // even when multiple directories in the cache name the same object.
    for i in 0..8 {
        let dir = root.join(format!("alias{i}"));
        fs::create_dir(&dir)?;
        fs::write(dir.join("f0"), "data")?;
    }
    git(root, &["add", "."])?;
    let tree = git(root, &["write-tree"])?;
    // Under default core.fsync (committed,-loose-object), commit skips loose-object fsyncs.
    let default_events = commit_io(root)?;
    assert_eq!(
        default_events
            .matches("rgit-test-write-io obj-file-sync 1")
            .count(),
        0
    );
    assert_eq!(
        git(root, &["rev-parse", "HEAD^{tree}"])?.stdout,
        tree.stdout
    );
    // Under core.fsync=all, commit still batches existing loose tree syncs without skipping any.
    git(root, &["config", "core.fsync", "all"])?;
    let events = commit_io(root)?;
    // 50 subtrees, the root, the new commit and its loose parent.
    assert_eq!(
        events.matches("rgit-test-write-io obj-file-sync 1").count(),
        53
    );
    let batches = events
        .matches("rgit-test-write-io obj-reuse-batch 1")
        .count();
    assert!((1..=3).contains(&batches), "{events}");
    assert_eq!(
        git(root, &["rev-parse", "HEAD^{tree}"])?.stdout,
        tree.stdout
    );
    Ok(())
}
