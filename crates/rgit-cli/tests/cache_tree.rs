//! PWR-1000. C Git builds the historical objects, drives a separate index
//! and checks the candidate's published trees without refreshing its cache.
use crate::support::{Result, git, git_command, in_process};
use crate::wave6_support::{Driver, command, pipe};
use rgit_core::store::{hotpath_counters, reset_hotpath_counters};
use std::{fs, path::Path};

fn input(root: &Path, args: &[&str], data: &[u8]) -> Result<String> {
    let result = pipe(git_command(root).args(args), data)?;
    assert!(result.status.success(), "{args:?} {result:?}");
    Ok(String::from_utf8(result.stdout)?.trim().to_owned())
}

fn fixture(root: &Path, hash: &str) -> Result<String> {
    git(root, &["init", "-qb", "main", "--object-format", hash])?;
    git(root, &["config", "core.autocrlf", "false"])?;
    let blob = input(root, &["hash-object", "-w", "--stdin"], b"initial\n")?;
    let mut raw = b"100664 pci.h\0".to_vec();
    for i in (0..blob.len()).step_by(2) {
        raw.push(u8::from_str_radix(&blob[i..i + 2], 16)?);
    }
    let old = input(
        root,
        &["hash-object", "-w", "--literally", "-t", "tree", "--stdin"],
        &raw,
    )?;
    let tree = input(
        root,
        &["mktree"],
        format!("040000 tree {old}\tlegacy\n100644 blob {blob}\ttouch\n").as_bytes(),
    )?;
    let base = input(root, &["commit-tree", &tree], b"base\n")?;
    git(root, &["update-ref", "HEAD", &base])?;
    git(root, &["read-tree", "--reset", "-u", "HEAD"])?;
    Ok(old)
}

fn candidate(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = in_process(command(Driver::Rgit, root).args(args), &[])?;
    assert!(output.status.success(), "{args:?} {output:?}");
    Ok(output.stdout)
}

#[test]
fn legacy_mode_survives_sibling_edit_and_commit() -> Result {
    for hash in ["sha1", "sha256"] {
        let oracle = tempfile::tempdir()?;
        let actual = tempfile::tempdir()?;
        let old = fixture(actual.path(), hash)?;
        assert_eq!(old, fixture(oracle.path(), hash)?);
        for root in [oracle.path(), actual.path()] {
            fs::write(root.join("touch"), b"changed\n")?;
        }
        for args in [&["add", "touch"][..], &["commit", "-qm", "edit"]] {
            git(oracle.path(), args)?;
            candidate(actual.path(), args)?;
        }
        assert_eq!(
            git(actual.path(), &["rev-parse", "HEAD:legacy"])?.stdout,
            format!("{old}\n").as_bytes()
        );
        assert_eq!(
            git(actual.path(), &["rev-parse", "HEAD"])?.stdout,
            git(oracle.path(), &["rev-parse", "HEAD"])?.stdout
        );
        git(actual.path(), &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn replay_commit_repairs_malformed_bytes_after_verbatim_cleanup() -> Result {
    for hash in ["sha1", "sha256"] {
        let oracle = tempfile::tempdir()?;
        let actual = tempfile::tempdir()?;
        for root in [oracle.path(), actual.path()] {
            fixture(root, hash)?;
        }
        let args = [
            "commit",
            "-q",
            "--allow-empty",
            "--cleanup=verbatim",
            "-F",
            "-",
        ];
        for message in [
            &b"patch\n\nSigned-off-by: \xa0Test <test@example.invalid>\n"[..],
            b"mixed \xc3\xa9\xa0\xff\n\n\xe2\x82\xac\xef\xbf\xbf\xe2\x82",
        ] {
            let expected = pipe(git_command(oracle.path()).args(args), message)?;
            assert!(expected.status.success(), "{expected:?}");
            let result = in_process(command(Driver::Rgit, actual.path()).args(args), message)?;
            assert!(result.status.success(), "{result:?}");
            for probe in [
                &["cat-file", "commit", "HEAD"][..],
                &["reflog", "-1", "--format=%gs"],
            ] {
                assert_eq!(
                    git(actual.path(), probe)?.stdout,
                    git(oracle.path(), probe)?.stdout
                );
            }
        }
    }
    Ok(())
}

#[test]
fn one_deep_change_only_builds_ancestors() -> Result {
    for width in [8, 32, 128] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-qb", "main"])?;
        for n in 0..width {
            let dir = root.join(format!("d{n}/a/b/c"));
            fs::create_dir_all(&dir)?;
            fs::write(dir.join("file"), format!("{n}\n"))?;
        }
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", "base"])?;
        fs::write(root.join("d0/a/b/c/file"), "edit\n")?;
        candidate(root, &["add", "d0/a/b/c/file"])?;
        reset_hotpath_counters();
        candidate(root, &["commit", "-qm", "edit"])?;
        let work = hotpath_counters();
        assert_eq!(work.tree_hashes, 5, "width={width} {work:?}");
        assert_eq!(work.tree_builds, 5, "width={width} {work:?}");
        assert_eq!(work.tree_writes, 5, "width={width} {work:?}");
        assert_eq!(work.commit_blob_candidates, 1, "width={width} {work:?}");
        let before = fs::read(root.join(".git/index"))?;
        assert_eq!(
            git(root, &["write-tree"])?.stdout,
            git(root, &["rev-parse", "HEAD^{tree}"])?.stdout
        );
        assert_eq!(
            before,
            fs::read(root.join(".git/index"))?,
            "Git had to repair TREE"
        );
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

/// Compare independently staged branches at every transition. Reading the
/// candidate index with git write-tree before the assertion would repair it.
#[test]
fn mixed_edits_preserve_only_untouched_directories() -> Result {
    let runs = std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1usize);
    for hash in ["sha1", "sha256"] {
        for seed in 0..runs {
            let left = tempfile::tempdir()?;
            let right = tempfile::tempdir()?;
            let (oracle, actual) = (left.path(), right.path());
            let legacy = fixture(actual, hash)?;
            fixture(oracle, hash)?;
            // Cover both encodings in the default run. Extended seeds cross
            // the other hash/encoding combinations without doubling CI time.
            let v4 = (seed % 2 == 0) == (hash == "sha256");
            let mut id = b"legacy\x001 0\n".to_vec();
            for i in (0..legacy.len()).step_by(2) {
                id.push(u8::from_str_radix(&legacy[i..i + 2], 16)?);
            }
            for root in [oracle, actual] {
                if v4 {
                    git(root, &["config", "index.version", "4"])?;
                }
                git(root, &["branch", "base"])?;
                fs::create_dir_all(root.join("src/deep"))?;
                for file in ["src/deep/file", "src/deep/spare"] {
                    fs::write(root.join(file), file)?;
                }
            }
            let mut step = 0;
            let mut check = |args: &[&str]| -> Result {
                step += 1;
                let msg = format!("{hash} seed={seed} step={step} {args:?}");
                git(oracle, args)?;
                candidate(actual, args)?;
                let image = fs::read(actual.join(".git/index"))?;
                if v4 {
                    assert_eq!(image[7], 4, "{msg}");
                    let width = legacy.len() / 2;
                    let marker = image.len() - 12 - 2 * width;
                    assert_eq!(&image[marker..marker + 4], b"EOIE", "{msg}");
                }
                assert!(
                    image.windows(id.len()).any(|s| s == id),
                    "{msg} lost legacy node"
                );
                assert_eq!(
                    git(actual, &["ls-files", "-s", "-z"])?.stdout,
                    git(oracle, &["ls-files", "-s", "-z"])?.stdout,
                    "{msg}"
                );
                assert_eq!(
                    candidate(actual, &["write-tree"])?,
                    git(oracle, &["write-tree"])?.stdout,
                    "{msg}"
                );
                assert_eq!(
                    git(actual, &["rev-parse", "HEAD"])?.stdout,
                    git(oracle, &["rev-parse", "HEAD"])?.stdout,
                    "{msg}"
                );
                Ok(())
            };
            if v4 {
                check(&["update-index", "--index-version", "4"])?;
            }
            check(&["add", "src"])?;
            check(&["commit", "-qm", "start"])?;
            let mut state = seed as u64 + 1;
            let mut path = "src/deep/file";
            for n in 0..6 {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                match if n < 2 {
                    n
                } else {
                    ((state >> 32) % 4) as usize
                } {
                    0 => {
                        let next = if path == "src/deep/file" {
                            "src/moved"
                        } else {
                            "src/deep/file"
                        };
                        check(&["mv", path, next])?;
                        path = next;
                    }
                    1 => {
                        check(&["rm", "-f", path])?;
                        for root in [oracle, actual] {
                            fs::write(root.join(path), format!("{state}\n"))?;
                        }
                        check(&["add", path])?;
                    }
                    2 => check(&["update-index", "--chmod=+x", path])?,
                    _ => {
                        for root in [oracle, actual] {
                            fs::write(root.join(path), format!("{state}\n"))?;
                        }
                        check(&["add", path])?;
                    }
                }
            }
            check(&["commit", "-qm", "finish"])?;
            check(&["reset", "--hard", "HEAD^"])?;
            check(&["checkout", "base"])?;
            check(&["read-tree", "main"])?;
            git(actual, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn refresh_loses_to_concurrent_staging() -> Result {
    for (point, hash) in [
        ("commit.objects-written", "sha1"),
        ("commit.ref-locked", "sha256"),
    ] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fixture(root, hash)?;
        fs::write(root.join("touch"), "first")?;
        candidate(root, &["add", "touch"])?;
        let paused = crate::lifecycle_support::crash::Paused::spawn(
            command(Driver::Rgit, root).args(["commit", "-qm", "first"]),
            point,
        )?;
        let lock = root.join(".git/index.lock");
        assert!(!lock.exists(), "{point}");
        fs::write(root.join("touch"), "second")?;
        git(root, &["add", "touch"])?;
        let concurrent = fs::read(root.join(".git/index"))?;
        let result = paused.release()?;
        assert!(result.status.success(), "{point}: {result:?}");
        assert!(!lock.exists(), "{point}");
        assert_eq!(fs::read(root.join(".git/index"))?, concurrent, "{point}");
        assert_eq!(git(root, &["show", ":touch"])?.stdout, b"second");
        assert_eq!(git(root, &["show", "HEAD:touch"])?.stdout, b"first");
        // The next refresh must converge on the other writer's staged tree.
        let tree = candidate(root, &["write-tree"])?;
        let name = format!("{}:touch", std::str::from_utf8(&tree)?.trim());
        assert_eq!(git(root, &["show", &name])?.stdout, b"second");
        let refreshed = fs::read(root.join(".git/index"))?;
        assert_eq!(git(root, &["write-tree"])?.stdout, tree);
        assert_eq!(fs::read(root.join(".git/index"))?, refreshed);
    }
    Ok(())
}

#[test]
fn explicit_empty_subtree_and_conflict_follow_git() -> Result {
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        let empty = input(root, &["mktree"], b"")?;
        let tree = input(
            root,
            &["mktree"],
            format!("040000 tree {empty}\tempty\n").as_bytes(),
        )?;
        candidate(root, &["read-tree", &tree])?;
        assert_eq!(
            candidate(root, &["write-tree"])?,
            format!("{tree}\n").as_bytes()
        );
        fs::write(root.join("file"), "one\n")?;
        candidate(root, &["add", "file"])?;
        let expected = git(root, &["hash-object", "file"])?.stdout;
        let oid = std::str::from_utf8(&expected)?.trim();
        let want = input(
            root,
            &["mktree"],
            format!("100644 blob {oid}\tfile\n").as_bytes(),
        )?;
        assert_eq!(
            candidate(root, &["write-tree"])?,
            format!("{want}\n").as_bytes()
        );
        let conflict = format!(
            "0 {}\tfile\n100644 {oid} 2\tfile\n100644 {oid} 3\tfile\n",
            "0".repeat(oid.len())
        );
        let update = in_process(
            command(Driver::Rgit, root).args(["update-index", "--index-info"]),
            conflict.as_bytes(),
        )?;
        assert!(update.status.success(), "{update:?}");
        let before = fs::read(root.join(".git/index"))?;
        for args in [&["write-tree"][..], &["commit", "-qm", "bad"]] {
            assert!(
                !in_process(command(Driver::Rgit, root).args(args), &[])?
                    .status
                    .success()
            );
            assert_eq!(before, fs::read(root.join(".git/index"))?);
        }
        git(root, &["fsck", "--strict"])?;
    }
    Ok(())
}

#[test]
fn commit_staging_keeps_verified_sizes_after_an_old_index() -> Result {
    use std::time::{Duration, UNIX_EPOCH};
    for hash in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-qb", "main", "--object-format", hash])?;
        let path = root.join("file");
        fs::write(&path, "base")?;
        git(root, &["add", "file"])?;
        git(root, &["commit", "-qm", "base"])?;
        let index = root.join(".git/index");
        for (args, data) in [
            (&["commit", "-qam", "all"][..], "staged by all"),
            (
                &["commit", "--include", "-qm", "include", "--", "file"],
                "included",
            ),
        ] {
            let old = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
            fs::File::options()
                .write(true)
                .open(&index)?
                .set_modified(old)?;
            fs::write(&path, data)?;
            fs::File::options()
                .write(true)
                .open(&path)?
                .set_modified(old + Duration::from_secs(10))?;
            candidate(root, args)?;
            assert_eq!(git(root, &["show", "HEAD:file"])?.stdout, data.as_bytes());
            // First entry's size word follows the header and nine stat words.
            let bytes = fs::read(&index)?;
            assert_eq!(
                &bytes[48..52],
                &(data.len() as u32).to_be_bytes(),
                "{args:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn staged_file_replaces_empty_cache_tree_and_its_descendants() -> Result {
    for hash in ["sha1", "sha256"] {
        for args in [
            &["add", "a/empty"][..],
            &["update-index", "--add", "a/empty"],
        ] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            git(root, &["init", "-qb", "main", "--object-format", hash])?;
            let empty = input(root, &["mktree"], b"")?;
            let wrap = |id: &str, name: &str| {
                input(
                    root,
                    &["mktree"],
                    format!("040000 tree {id}\t{name}\n").as_bytes(),
                )
            };
            let nested = wrap(&empty, "nested")?;
            let tree = wrap(&wrap(&nested, "empty")?, "a")?;
            candidate(root, &["read-tree", &tree])?;
            assert_eq!(
                candidate(root, &["write-tree", "--prefix=a/empty/"])?,
                format!("{nested}\n").as_bytes()
            );
            fs::create_dir_all(root.join("a"))?;
            fs::write(root.join("a/empty"), "now a file")?;
            candidate(root, args)?;
            // Check before a full write-tree can repair the invalidated parent.
            for prefix in ["--prefix=a/empty/", "--prefix=a/empty/nested/"] {
                let out = in_process(
                    command(Driver::Rgit, root).args(["write-tree", prefix]),
                    &[],
                )?;
                assert!(!out.status.success(), "{args:?} {prefix} {out:?}");
            }
            let root_id = candidate(root, &["write-tree"])?;
            let spec = format!("{}:a/empty", std::str::from_utf8(&root_id)?.trim());
            assert_eq!(git(root, &["cat-file", "-t", &spec])?.stdout, b"blob\n");
            git(root, &["fsck", "--strict"])?;
        }
    }
    Ok(())
}

#[test]
fn partial_commit_keeps_unselected_parent_and_real_index_distinct() -> Result {
    for extra in ["another", "legacy/pci.h"] {
        for hash in ["sha1", "sha256"] {
            let oracle = tempfile::tempdir()?;
            let actual = tempfile::tempdir()?;
            for root in [oracle.path(), actual.path()] {
                fixture(root, hash)?;
                fs::write(root.join(extra), "staged for later\n")?;
                git(root, &["add", extra])?;
                fs::write(root.join("touch"), "selected\n")?;
            }
            let args = ["commit", "-qm", "partial", "--", "touch"];
            git(oracle.path(), &args)?;
            candidate(actual.path(), &args)?;
            for args in [["rev-parse", "HEAD"], ["ls-files", "-s"]] {
                assert_eq!(
                    git(actual.path(), &args)?.stdout,
                    git(oracle.path(), &args)?.stdout
                );
            }
            assert_eq!(
                candidate(actual.path(), &["write-tree"])?,
                git(oracle.path(), &["write-tree"])?.stdout
            );
        }
    }
    Ok(())
}
