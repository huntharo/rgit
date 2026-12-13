//! PWR-498: commit-graph generation data v2 (GDA2/GDO2) and split chains,
//! MIDX reachability bitmaps with `rev-list --use-bitmap-index`, and deep
//! `fsck` flags, each compared against black-box C Git on independent
//! fixtures for SHA-1/SHA-256 with files and reftable refs.
#[allow(unused_imports)]
use crate::lifecycle_support;
#[allow(unused_imports)]
use crate::support;

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::Output,
};

use support::{Result, git, git_command, rgit};

const SHAPES: [(&str, &str); 4] = [
    ("sha1", "files"),
    ("sha256", "files"),
    ("sha1", "reftable"),
    ("sha256", "reftable"),
];

fn ok(root: &Path, args: &[&str]) -> Result<Output> {
    let out = rgit(root, args)?;
    assert!(
        out.status.success(),
        "rgit {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out)
}

fn text(out: &Output) -> Result<String> {
    Ok(String::from_utf8(out.stdout.clone())?.trim_end().to_owned())
}

fn init(hash: &str, refs: &str) -> Result<Option<tempfile::TempDir>> {
    let root = tempfile::tempdir()?;
    let mut args = vec!["init", "-q", "-b", "main", "--object-format", hash];
    if refs == "reftable" {
        args.push("--ref-format=reftable");
    }
    let out = git_command(root.path()).args(&args).output()?;
    if refs == "reftable" && !out.status.success() {
        eprintln!("SKIP: installed C Git cannot initialize reftable ({hash})");
        return Ok(None);
    }
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Detached C Git auto-maintenance would repack fixtures concurrently.
    git(root.path(), &["config", "gc.auto", "0"])?;
    git(root.path(), &["config", "maintenance.auto", "false"])?;
    Ok(Some(root))
}

fn commit_at(root: &Path, message: &str, seconds: u64) -> Result {
    let date = format!("@{seconds} +0000");
    let out = git_command(root)
        .env("GIT_COMMITTER_DATE", &date)
        .env("GIT_AUTHOR_DATE", &date)
        .args(["commit", "-q", "--allow-empty", "-m", message])
        .output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

/// A root dated far in the future (corrected-date offsets overflow into
/// GDO2), two branches and an octopus merge (EDGE).
fn dated_history(root: &Path) -> Result {
    fs::write(root.join("f"), b"a\n")?;
    git(root, &["add", "f"])?;
    commit_at(root, "root", 8_000_000_000)?;
    commit_at(root, "child", 100)?;
    for branch in ["b1", "b2"] {
        git(root, &["checkout", "-q", "-b", branch, "main~1"])?;
        commit_at(root, branch, 1_700_000_000)?;
    }
    git(root, &["checkout", "-q", "main"])?;
    git(
        root,
        &["merge", "-q", "--no-edit", "-m", "octopus", "b1", "b2"],
    )?;
    Ok(())
}

fn info(root: &Path) -> PathBuf {
    root.join(".git/objects/info")
}

fn chain(root: &Path) -> Result<Option<String>> {
    let path = info(root).join("commit-graphs/commit-graph-chain");
    Ok(path
        .exists()
        .then(|| fs::read_to_string(path))
        .transpose()?)
}

/// The graph files a reader can see, with their bytes.
fn graph_files(root: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let mut files = Vec::new();
    let single = info(root).join("commit-graph");
    if single.exists() {
        files.push(("commit-graph".to_owned(), fs::read(single)?));
    }
    let dir = info(root).join("commit-graphs");
    if dir.exists() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            files.push((
                entry.file_name().to_string_lossy().into_owned(),
                fs::read(entry.path())?,
            ));
        }
    }
    files.sort();
    Ok(files)
}

fn make_writable(path: &Path) -> Result {
    let mut permissions = fs::metadata(path)?.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions)?;
    Ok(())
}

fn overwrite(path: &Path, data: &[u8]) -> Result {
    make_writable(path)?;
    fs::write(path, data)?;
    Ok(())
}

fn copy_dir(from: &Path, to: &Path) -> Result {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn clone_fixture(source: &Path) -> Result<tempfile::TempDir> {
    let copy = tempfile::tempdir()?;
    copy_dir(source, copy.path())?;
    Ok(copy)
}

fn chunk_offset(file: &[u8], id: &[u8; 4]) -> Option<usize> {
    let count = usize::from(file[6]);
    (0..count).find_map(|row| {
        let at = 8 + row * 12;
        if &file[at..at + 4] != id {
            return None;
        }
        Some(u64::from_be_bytes(file[at + 4..at + 12].try_into().ok()?) as usize)
    })
}

#[test]
fn gdat_single_graphs_are_byte_identical_and_cross_verify() -> Result {
    for (hash, refs) in SHAPES {
        let Some(temp) = init(hash, refs)? else {
            continue;
        };
        let root = temp.path();
        dated_history(root)?;
        ok(root, &["commit-graph", "write", "--reachable"])?;
        let ours = fs::read(info(root).join("commit-graph"))?;
        assert!(chunk_offset(&ours, b"GDA2").is_some(), "{hash}/{refs}");
        assert!(chunk_offset(&ours, b"GDO2").is_some(), "{hash}/{refs}");
        assert!(chunk_offset(&ours, b"EDGE").is_some(), "{hash}/{refs}");
        git(root, &["commit-graph", "verify"])?;
        git(root, &["fsck", "--strict"])?;
        git(root, &["commit-graph", "write", "--reachable"])?;
        assert_eq!(
            fs::read(info(root).join("commit-graph"))?,
            ours,
            "{hash}/{refs}: rgit and C Git graphs differ"
        );
        ok(root, &["commit-graph", "verify"])?;
        assert_eq!(rgit(root, &["fsck", "--strict"])?.status.code(), Some(0));

        // commitGraph.generationVersion=1 omits generation data like C Git.
        git(root, &["config", "commitGraph.generationVersion", "1"])?;
        ok(root, &["commit-graph", "write", "--reachable"])?;
        let v1 = fs::read(info(root).join("commit-graph"))?;
        assert!(chunk_offset(&v1, b"GDA2").is_none());
        git(root, &["commit-graph", "write", "--reachable"])?;
        assert_eq!(fs::read(info(root).join("commit-graph"))?, v1);
        ok(root, &["commit-graph", "verify"])?;
    }
    Ok(())
}

#[test]
fn split_chains_match_c_git_layer_for_layer() -> Result {
    for (hash, refs) in SHAPES {
        let Some(base) = init(hash, refs)? else {
            continue;
        };
        for i in 0..10 {
            commit_at(base.path(), &format!("c{i}"), 1_700_000_000 + i)?;
        }
        let expected = clone_fixture(base.path())?;
        let actual = clone_fixture(base.path())?;
        let steps: &[(usize, &[&str])] = &[
            (0, &[]),
            (1, &["--split"]),
            (1, &["--split"]),
            (3, &["--split"]),
            (2, &["--split=no-merge"]),
            (1, &["--split", "--size-multiple=4"]),
            (1, &["--split", "--max-commits=0"]),
            (30, &["--split"]),
            (1, &["--split=replace"]),
            (1, &[]),
            (2, &["--split=no-merge"]),
        ];
        let mut tick = 1_800_000_000;
        for (step, (count, options)) in steps.iter().enumerate() {
            for repo in [expected.path(), actual.path()] {
                for i in 0..*count {
                    commit_at(repo, &format!("s{step}-{i}"), tick + i as u64)?;
                }
            }
            tick += 100;
            let mut args = vec!["commit-graph", "write", "--reachable"];
            args.extend_from_slice(options);
            git(expected.path(), &args)?;
            ok(actual.path(), &args)?;
            assert_eq!(
                graph_files(actual.path())?,
                graph_files(expected.path())?,
                "{hash}/{refs} step {step} {options:?}"
            );
            git(actual.path(), &["commit-graph", "verify"])?;
            ok(expected.path(), &["commit-graph", "verify"])?;
            ok(actual.path(), &["commit-graph", "verify", "--shallow"])?;
        }
        // rgit reads a C Git chain written with --no-merge layers.
        commit_at(expected.path(), "tail", tick)?;
        git(
            expected.path(),
            &["commit-graph", "write", "--reachable", "--split=no-merge"],
        )?;
        assert!(chain(expected.path())?.is_some_and(|c| c.lines().count() >= 2));
        ok(expected.path(), &["commit-graph", "verify"])?;
        assert_eq!(rgit(expected.path(), &["fsck"])?.status.code(), Some(0));
    }
    Ok(())
}

#[test]
fn generation_pruned_ancestry_agrees_with_c_git() -> Result {
    for (hash, refs) in SHAPES {
        let Some(temp) = init(hash, refs)? else {
            continue;
        };
        let root = temp.path();
        dated_history(root)?;
        git(root, &["branch", "old", "main~1"])?;
        for i in 0..20 {
            commit_at(root, &format!("tail {i}"), 1_000 + i)?;
        }
        for split in [false, true] {
            let mut args = vec!["commit-graph", "write", "--reachable"];
            if split {
                args.push("--split=no-merge");
            }
            ok(root, &args)?;
            for (ancestor, descendant) in [
                ("old", "main"),
                ("main", "old"),
                ("b1", "b2"),
                ("b1", "main"),
                ("main~5", "main~2"),
                ("main~2", "main~5"),
            ] {
                let expected = git_command(root)
                    .args(["merge-base", "--is-ancestor", ancestor, descendant])
                    .output()?;
                let actual = rgit(root, &["merge-base", "--is-ancestor", ancestor, descendant])?;
                assert_eq!(
                    actual.status.code(),
                    expected.status.code(),
                    "{hash}/{refs} split={split} {ancestor} {descendant}"
                );
            }
        }
    }
    Ok(())
}

// upstream=t5318
#[test]
fn corrupt_generation_data_fails_verify_and_fsck() -> Result {
    for hash in ["sha1", "sha256"] {
        let temp = init(hash, "files")?.ok_or("files refs")?;
        let root = temp.path();
        dated_history(root)?;
        ok(root, &["commit-graph", "write", "--reachable"])?;
        let path = info(root).join("commit-graph");
        let original = fs::read(&path)?;
        let at = chunk_offset(&original, b"GDA2").ok_or("GDA2")?;
        // Corrupt an inline offset; neighbouring GDO2 values can be equal.
        let row = (0..5)
            .find(|row| original[at + row * 4] & 0x80 == 0)
            .ok_or("inline GDA2 offset")?;
        let mut bad = original.clone();
        bad[at + row * 4 + 3] ^= 0x01;
        // Keep the trailer valid so only the generation data is wrong.
        let width = if hash == "sha1" { 20 } else { 32 };
        let end = bad.len() - width;
        let trailer = if hash == "sha1" {
            lifecycle_support::sha::sha1(&bad[..end]).to_vec()
        } else {
            lifecycle_support::sha::sha256(&bad[..end]).to_vec()
        };
        bad[end..].copy_from_slice(&trailer);
        overwrite(&path, &bad)?;
        assert_ne!(
            git_command(root)
                .args(["commit-graph", "verify"])
                .output()?
                .status
                .code(),
            Some(0)
        );
        assert_eq!(
            rgit(root, &["commit-graph", "verify"])?.status.code(),
            Some(1)
        );
        let fsck = rgit(root, &["fsck"])?;
        assert_eq!(fsck.status.code(), Some(16), "{hash}");
        assert!(String::from_utf8_lossy(&fsck.stderr).contains("corrected commit date"));
        // Reject the generation shortcut, but answer from parent edges.
        for (from, to, status) in [("b1", "main", 0), ("main", "b1", 1)] {
            let out = rgit(root, &["merge-base", "--is-ancestor", from, to])?;
            assert_eq!(out.status.code(), Some(status), "{out:?}");
            assert!(out.stdout.is_empty());
            assert_eq!(
                String::from_utf8(out.stderr)?.trim_end(),
                "warning: malformed commit-graph corrected commit date; using object history"
            );
        }
        overwrite(&path, &original)?;
        ok(root, &["fsck"])?;
    }
    Ok(())
}

fn multi_pack_fixture(hash: &str, refs: &str) -> Result<Option<tempfile::TempDir>> {
    let Some(temp) = init(hash, refs)? else {
        return Ok(None);
    };
    let root = temp.path();
    for i in 0..4 {
        fs::create_dir_all(root.join(format!("d{i}")))?;
        fs::write(root.join(format!("d{i}/f")), format!("{i}\n"))?;
        fs::write(root.join("shared"), format!("revision {i}\n"))?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", &format!("c{i}")])?;
        git(root, &["repack", "-dq"])?;
    }
    git(root, &["tag", "-a", "v1", "-m", "tag", "HEAD~1"])?;
    git(root, &["branch", "side", "HEAD~2"])?;
    git(root, &["repack", "-dq"])?;
    Ok(Some(temp))
}

fn midx_files(root: &Path) -> Result<Vec<String>> {
    let mut names: Vec<_> = fs::read_dir(root.join(".git/objects/pack"))?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_>>()?;
    names.retain(|name| name.starts_with("multi-pack-index"));
    names.sort();
    Ok(names)
}

const BITMAP_QUERIES: &[&[&str]] = &[
    &["--count", "--objects", "--all"],
    &["--count", "--all"],
    &["--count", "HEAD"],
    &["--count", "HEAD~1..HEAD"],
    &["--count", "--objects", "^HEAD~2", "HEAD"],
    &["--count", "--objects", "side..main"],
    &["--count", "v1"],
    &["--count", "--objects", "--tags"],
];

fn compare_bitmap_queries(root: &Path, label: &str) -> Result {
    for query in BITMAP_QUERIES {
        let mut args = vec!["rev-list", "--use-bitmap-index"];
        args.extend_from_slice(query);
        let expected = text(&git(root, &args)?)?;
        let actual = text(&ok(root, &args)?)?;
        assert_eq!(actual, expected, "{label} {query:?}");
        let mut walk = vec!["rev-list", "--no-use-bitmap-index"];
        walk.extend_from_slice(query);
        assert_eq!(text(&ok(root, &walk)?)?, expected, "{label} walk {query:?}");
    }
    let listed = |out: &Output| -> Result<BTreeSet<String>> {
        Ok(String::from_utf8(out.stdout.clone())?
            .lines()
            .map(|line| line.split(' ').next().unwrap_or_default().to_owned())
            .collect())
    };
    for range in [&["--all"][..], &["^HEAD~1", "HEAD"]] {
        let mut args = vec!["rev-list", "--objects", "--use-bitmap-index"];
        args.extend_from_slice(range);
        let actual = ok(root, &args)?;
        assert_eq!(
            listed(&actual)?,
            listed(&git(root, &args)?)?,
            "{label} {range:?}"
        );
        // A bitmap listing prints IDs without paths, commits first.
        assert!(text(&actual)?.lines().all(|line| !line.contains(' ')));
    }
    Ok(())
}

// upstream=t7705
#[test]
fn midx_bitmaps_round_trip_and_answer_rev_list_like_c_git() -> Result {
    for (hash, refs) in SHAPES {
        let Some(temp) = multi_pack_fixture(hash, refs)? else {
            continue;
        };
        let root = temp.path();
        let packs = fs::read_dir(root.join(".git/objects/pack"))?
            .filter(|entry| {
                entry
                    .as_ref()
                    .is_ok_and(|entry| entry.path().extension().is_some_and(|e| e == "pack"))
            })
            .count();
        assert!(packs >= 3, "{hash}/{refs}: {packs} packs");
        let label = format!("{hash}/{refs}");

        ok(root, &["multi-pack-index", "write", "--bitmap"])?;
        let files = midx_files(root)?;
        assert!(
            files.iter().any(|name| name.ends_with(".bitmap")),
            "{label}: {files:?}"
        );
        git(root, &["multi-pack-index", "verify"])?;
        git(root, &["fsck", "--strict"])?;
        ok(root, &["multi-pack-index", "verify"])?;
        compare_bitmap_queries(root, &format!("{label} rgit bitmap"))?;
        let verbose = rgit(root, &["fsck", "--verbose"])?;
        assert_eq!(verbose.status.code(), Some(0));
        assert!(String::from_utf8_lossy(&verbose.stderr).contains("Verifying bitmap"));

        // A preferred pack is honoured and still yields a valid bitmap.
        let newest = fs::read_dir(root.join(".git/objects/pack"))?
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".pack"))
            .max()
            .ok_or("pack")?;
        ok(
            root,
            &[
                "multi-pack-index",
                "write",
                "--bitmap",
                &format!("--preferred-pack={newest}"),
            ],
        )?;
        git(root, &["multi-pack-index", "verify"])?;
        compare_bitmap_queries(root, &format!("{label} preferred"))?;
        let bad = rgit(
            root,
            &[
                "multi-pack-index",
                "write",
                "--bitmap",
                "--preferred-pack=pack-missing.pack",
            ],
        )?;
        assert_eq!(bad.status.code(), Some(128), "{label}");

        // rgit reads a bitmap C Git wrote for its own MIDX.
        for name in midx_files(root)? {
            fs::remove_file(root.join(".git/objects/pack").join(name))?;
        }
        git(root, &["multi-pack-index", "write", "--bitmap"])?;
        ok(root, &["multi-pack-index", "verify"])?;
        compare_bitmap_queries(root, &format!("{label} C Git bitmap"))?;
        assert_eq!(rgit(root, &["fsck", "--strict"])?.status.code(), Some(0));

        // And repack --write-midx --write-bitmap-index interoperates too.
        ok(
            root,
            &["repack", "-ad", "--write-midx", "--write-bitmap-index"],
        )?;
        git(root, &["multi-pack-index", "verify"])?;
        compare_bitmap_queries(root, &format!("{label} repack bitmap"))?;
    }
    Ok(())
}

#[test]
fn fsck_detects_corrupt_bitmaps_and_chain_layers() -> Result {
    for hash in ["sha1", "sha256"] {
        let temp = multi_pack_fixture(hash, "files")?.ok_or("files refs")?;
        let root = temp.path();
        ok(root, &["multi-pack-index", "write", "--bitmap"])?;
        ok(root, &["commit-graph", "write", "--reachable", "--split"])?;
        ok(root, &["fsck", "--strict"])?;
        let pack = root.join(".git/objects/pack");
        let bitmap = midx_files(root)?
            .into_iter()
            .find(|name| name.ends_with(".bitmap"))
            .ok_or("bitmap")?;
        let original = fs::read(pack.join(&bitmap))?;
        let mut bad = original.clone();
        let middle = bad.len() / 2;
        bad[middle] ^= 0x40;
        overwrite(&pack.join(&bitmap), &bad)?;
        let out = rgit(root, &["fsck"])?;
        assert_eq!(out.status.code(), Some(1), "{hash}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("bitmap"));
        overwrite(&pack.join(&bitmap), &original)?;
        ok(root, &["fsck"])?;

        let layer = chain(root)?
            .ok_or("chain")?
            .lines()
            .last()
            .ok_or("layer")?
            .to_owned();
        let path = info(root).join(format!("commit-graphs/graph-{layer}.graph"));
        let original = fs::read(&path)?;
        let mut bad = original.clone();
        *bad.last_mut().ok_or("empty layer")? ^= 1;
        overwrite(&path, &bad)?;
        assert_eq!(rgit(root, &["fsck"])?.status.code(), Some(16), "{hash}");
        assert_eq!(
            rgit(root, &["commit-graph", "verify"])?.status.code(),
            Some(1)
        );
        overwrite(&path, &original)?;
        ok(root, &["commit-graph", "verify"])?;
    }
    Ok(())
}

/// Dangling blob, reflog-only commit, annotated and lightweight tags, a
/// staged-only blob and a nested tree.
fn fsck_fixture(hash: &str, refs: &str) -> Result<Option<tempfile::TempDir>> {
    let Some(temp) = init(hash, refs)? else {
        return Ok(None);
    };
    let root = temp.path();
    fs::create_dir_all(root.join("d/e"))?;
    fs::write(root.join("d/f"), b"a\n")?;
    fs::write(root.join("d/e/g"), b"deep\n")?;
    git(root, &["add", "d"])?;
    git(root, &["commit", "-qm", "root"])?;
    fs::write(root.join("d/f"), b"b\n")?;
    git(root, &["commit", "-qam", "second"])?;
    git(root, &["tag", "-a", "v1", "-m", "tag"])?;
    git(root, &["tag", "light"])?;
    fs::write(root.join("staged"), b"staged\n")?;
    git(root, &["add", "staged"])?;
    fs::write(root.join("dangling"), b"dangling\n")?;
    git(root, &["hash-object", "-w", "dangling"])?;
    fs::remove_file(root.join("dangling"))?;
    git(root, &["checkout", "-q", "-b", "side"])?;
    fs::write(root.join("s"), b"side\n")?;
    git(root, &["add", "s"])?;
    git(root, &["commit", "-qm", "side"])?;
    git(root, &["checkout", "-q", "main"])?;
    git(root, &["branch", "-qD", "side"])?;
    Ok(Some(temp))
}

fn sorted_lines(out: &Output) -> Result<Vec<String>> {
    let mut lines: Vec<_> = String::from_utf8(out.stdout.clone())?
        .lines()
        .map(str::to_owned)
        .collect();
    lines.sort();
    Ok(lines)
}

fn same_fsck(root: &Path, args: &[&str], label: &str) -> Result {
    let mut argv = vec!["fsck"];
    argv.extend_from_slice(args);
    let expected = git_command(root).args(&argv).output()?;
    let actual = rgit(root, &argv)?;
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "{label} {args:?}: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(
        sorted_lines(&actual)?,
        sorted_lines(&expected)?,
        "{label} {args:?}"
    );
    Ok(())
}

const FSCK_FLAGS: &[&[&str]] = &[
    &[],
    &["--dangling"],
    &["--no-dangling"],
    &["--unreachable"],
    &["--no-reflogs"],
    &["--unreachable", "--no-reflogs"],
    &["--root", "--tags"],
    &["--root", "--tags", "--no-dangling", "--no-reflogs"],
    &["--cache"],
    &["--full", "--strict"],
    &["--no-full"],
    &["--connectivity-only"],
    &["--name-objects", "--unreachable"],
];

#[test]
fn fsck_flags_match_c_git_on_both_hashes_and_ref_backends() -> Result {
    for (hash, refs) in SHAPES {
        let Some(temp) = fsck_fixture(hash, refs)? else {
            continue;
        };
        let root = temp.path();
        let label = format!("{hash}/{refs}");
        for flags in FSCK_FLAGS {
            same_fsck(root, flags, &label)?;
        }
        let verbose = rgit(root, &["fsck", "--verbose"])?;
        let head = text(&git(root, &["rev-parse", "HEAD"])?)?;
        assert!(
            String::from_utf8_lossy(&verbose.stderr).contains(&format!("Checking commit {head}"))
        );
    }
    Ok(())
}

#[test]
fn fsck_names_broken_links_like_c_git() -> Result {
    for (hash, refs) in SHAPES {
        let Some(temp) = fsck_fixture(hash, refs)? else {
            continue;
        };
        let root = temp.path();
        let label = format!("{hash}/{refs}");
        // Remove one blob only the root commit names and one nested tree.
        for spec in ["HEAD~1:d/f", "HEAD:d/e"] {
            let oid = text(&git(root, &["rev-parse", spec])?)?;
            let path = root.join(".git/objects").join(&oid[..2]).join(&oid[2..]);
            make_writable(&path)?;
            fs::remove_file(path)?;
        }
        for flags in [
            &[][..],
            &["--connectivity-only"],
            &["--name-objects", "--no-reflogs"],
            &["--unreachable", "--root"],
        ] {
            same_fsck(root, flags, &label)?;
        }
        if refs == "files" {
            same_fsck(root, &["--name-objects"], &label)?;
        }
        let named = text(&rgit(root, &["fsck", "--name-objects", "--no-reflogs"])?)?;
        assert!(named.contains("broken link from"), "{label}: {named}");
        // The index cache-tree root (`:`) names the tree before any ref does.
        assert!(
            named.contains("missing tree") && named.contains(":e/)"),
            "{label}: {named}"
        );
    }
    Ok(())
}

#[test]
fn fsck_lost_found_writes_the_same_files_as_c_git() -> Result {
    for (hash, refs) in SHAPES {
        let Some(temp) = fsck_fixture(hash, refs)? else {
            continue;
        };
        let expected = clone_fixture(temp.path())?;
        let label = format!("{hash}/{refs}");
        let out = git_command(expected.path())
            .args(["fsck", "--lost-found"])
            .output()?;
        let ours = rgit(temp.path(), &["fsck", "--lost-found"])?;
        assert_eq!(ours.status.code(), out.status.code(), "{label}");
        assert_eq!(sorted_lines(&ours)?, sorted_lines(&out)?, "{label}");
        let tree = |root: &Path| -> Result<Vec<(String, Vec<u8>)>> {
            let mut files = Vec::new();
            for kind in ["commit", "other"] {
                let dir = root.join(".git/lost-found").join(kind);
                for entry in fs::read_dir(dir)? {
                    let entry = entry?;
                    files.push((
                        format!("{kind}/{}", entry.file_name().to_string_lossy()),
                        fs::read(entry.path())?,
                    ));
                }
            }
            files.sort();
            Ok(files)
        };
        let files = tree(temp.path())?;
        assert_eq!(files, tree(expected.path())?, "{label}");
        assert!(files.iter().any(|(name, _)| name.starts_with("commit/")));
        assert!(files.iter().any(|(_, data)| data == b"dangling\n"));
        // Repeating the run replaces the files in place.
        ok(temp.path(), &["fsck", "--lost-found"])?;
        assert_eq!(tree(temp.path())?, files);
        git(temp.path(), &["fsck", "--strict"])?;
    }
    Ok(())
}

fn remove_stale_locks(root: &Path) -> Result {
    for parent in [
        ".git",
        ".git/objects/info",
        ".git/objects/info/commit-graphs",
        ".git/objects/pack",
        ".git/lost-found/commit",
        ".git/lost-found/other",
    ] {
        let dir = root.join(parent);
        if !dir.exists() {
            continue;
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.path().extension().is_some_and(|ext| ext == "lock") {
                fs::remove_file(entry.path())?;
            }
        }
    }
    Ok(())
}

#[test]
fn interrupted_publications_leave_valid_state_and_retry() -> Result {
    let probe_root = init("sha1", "files")?.ok_or("files refs")?;
    commit_at(probe_root.path(), "probe", 1_700_000_000)?;
    let mut probe = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
    probe
        .arg("-C")
        .arg(probe_root.path())
        .args(["commit-graph", "write", "--reachable", "--split"])
        .env("RGIT_FAILPOINT", "maintenance.graph-before-chain:error");
    if probe.output()?.status.success() {
        eprintln!("SKIP: build without active failpoints");
        return Ok(());
    }
    let cases: &[(&str, &[&str])] = &[
        (
            "maintenance.graph-before-chain",
            &["commit-graph", "write", "--reachable", "--split"],
        ),
        (
            "maintenance.graph-before-publish",
            &["commit-graph", "write", "--reachable", "--split"],
        ),
        (
            "maintenance.graph-before-expire",
            &["commit-graph", "write", "--reachable", "--split"],
        ),
        (
            "maintenance.graph-before-expire",
            &["commit-graph", "write", "--reachable"],
        ),
        (
            "pack-plumbing.before-midx-bitmap",
            &["multi-pack-index", "write", "--bitmap"],
        ),
        (
            "pack-plumbing.before-midx",
            &["multi-pack-index", "write", "--bitmap"],
        ),
        ("fsck.lost-found-before-publish", &["fsck", "--lost-found"]),
    ];
    for hash in ["sha1", "sha256"] {
        for (point, args) in cases {
            let temp = fsck_fixture(hash, "files")?.ok_or("files refs")?;
            let root = temp.path();
            for i in 0..3 {
                commit_at(root, &format!("pre {i}"), 1_800_000_000 + i)?;
                git(root, &["repack", "-dq"])?;
            }
            ok(root, &["commit-graph", "write", "--reachable", "--split"])?;
            ok(root, &["multi-pack-index", "write"])?;
            commit_at(root, "new", 1_900_000_000)?;
            git(root, &["repack", "-dq"])?;
            let graphs = graph_files(root)?;
            let midx = fs::read(root.join(".git/objects/pack/multi-pack-index"))?;
            let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_rgit"));
            command.arg("-C").arg(root).args(*args);
            lifecycle_support::crash::with_failpoint(&mut command, &format!("{point}:abort"));
            lifecycle_support::crash::expect_abort(&command.output()?, point)?;
            let label = format!("{hash} {point} {args:?}");
            // A fresh C Git observes a complete old or new state.
            git(root, &["commit-graph", "verify"])?;
            git(root, &["multi-pack-index", "verify"])?;
            git(root, &["fsck", "--strict", "--no-dangling"])?;
            match *point {
                "maintenance.graph-before-chain" | "maintenance.graph-before-publish" => {
                    assert_eq!(chain(root)?, graphs_chain(&graphs), "{label}");
                }
                "pack-plumbing.before-midx-bitmap" | "pack-plumbing.before-midx" => {
                    assert_eq!(
                        fs::read(root.join(".git/objects/pack/multi-pack-index"))?,
                        midx,
                        "{label}"
                    );
                }
                _ => {}
            }
            remove_stale_locks(root)?;
            ok(root, args)?;
            git(root, &["commit-graph", "verify"])?;
            git(root, &["multi-pack-index", "verify"])?;
            ok(root, &["fsck", "--strict", "--no-dangling"])?;
        }
    }
    Ok(())
}

fn graphs_chain(files: &[(String, Vec<u8>)]) -> Option<String> {
    files
        .iter()
        .find(|(name, _)| name == "commit-graph-chain")
        .map(|(_, data)| String::from_utf8_lossy(data).into_owned())
}

#[cfg(target_os = "macos")]
#[test]
fn native_apfs_live_and_final_unmap_graph_bitmap_and_lost_found() -> Result {
    use std::process::Command;

    fn mapped(root: &Path, phase: &str, argv: &[&[&str]]) -> Result<Option<Vec<i32>>> {
        let helper = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/lifecycle_support/apfs_write_gate.py");
        let mut child = Command::new("python3");
        child.arg("-I").arg(helper).arg(root).arg(phase);
        for args in argv {
            child
                .args(["::command::", env!("CARGO_BIN_EXE_rgit"), "-C"])
                .arg(root)
                .args(*args);
        }
        let output = child.output()?;
        let log = String::from_utf8(output.stdout)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if log.contains("STATUS SKIP") {
            eprintln!("{log}");
            return Ok(None);
        }
        assert!(log.contains("STATUS PASS"), "{log}");
        eprintln!("{log}");
        log.lines()
            .filter_map(|line| line.strip_prefix("RESULT "))
            .map(|line| {
                Ok(line
                    .split_ascii_whitespace()
                    .next()
                    .ok_or("missing status")?
                    .parse::<i32>()?)
            })
            .collect::<Result<Vec<_>>>()
            .map(Some)
    }

    for phase in ["live", "final-unmap"] {
        for hash in ["sha1", "sha256"] {
            let temp = fsck_fixture(hash, "files")?.ok_or("files refs")?;
            let root = temp.path();
            fs::write(root.join("mapped"), vec![b'A'; 8192])?;
            git(root, &["add", "mapped"])?;
            git(root, &["commit", "-qm", "mapped"])?;
            git(root, &["repack", "-dq"])?;
            let Some(codes) = mapped(
                root,
                phase,
                &[
                    &["commit-graph", "write", "--reachable", "--split"],
                    &["multi-pack-index", "write", "--bitmap"],
                    &[
                        "rev-list",
                        "--count",
                        "--objects",
                        "--all",
                        "--use-bitmap-index",
                    ],
                    &["fsck", "--lost-found"],
                    &["fsck", "--strict", "--no-dangling"],
                ],
            )?
            else {
                continue;
            };
            assert_eq!(codes, [0, 0, 0, 0, 0], "{hash} {phase}");
            // The mapped edit is visible and the committed blob is intact.
            assert_eq!(fs::read(root.join("mapped"))?, vec![b'@'; 8192]);
            assert_eq!(
                git(root, &["show", "HEAD:mapped"])?.stdout,
                vec![b'A'; 8192]
            );
            git(root, &["commit-graph", "verify"])?;
            git(root, &["multi-pack-index", "verify"])?;
            git(root, &["fsck", "--strict"])?;
            assert!(root.join(".git/lost-found/other").is_dir());
            assert!(
                midx_files(root)?
                    .iter()
                    .any(|name| name.ends_with(".bitmap"))
            );
        }
    }
    Ok(())
}
