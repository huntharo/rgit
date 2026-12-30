//! Wave 16 Lane 4 (`W16-B` / PWR-1188 & `W16-G` / PWR-1192):
//! Core integration tests for transitive promisor reachability in `fsck` and
//! `prune`, plus promisor-aware `repack`, `repack --geometric`, `repack --cruft`,
//! and `gc` across SHA-1 and SHA-256 partial clones.

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};

use rgit_core::{
    Repository,
    maintenance::{FsckOptions, GcOptions, Prune, PruneOptions, RepackOptions},
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const HASHES: [&str; 2] = ["sha1", "sha256"];

fn git_raw(
    root: &Path,
    args: &[&str],
    input: Option<&[u8]>,
    no_lazy: bool,
) -> Result<std::process::Output> {
    let mut cmd = Command::new("git");
    cmd.current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.invalid")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.invalid")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if no_lazy {
        cmd.env("GIT_NO_LAZY_FETCH", "1");
    }
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn()?;
    if let Some(bytes) = input {
        use std::io::Write;
        child
            .stdin
            .take()
            .ok_or("missing git stdin")?
            .write_all(bytes)?;
    }
    Ok(child.wait_with_output()?)
}

fn git_ok(root: &Path, args: &[&str]) -> Result<String> {
    let out = git_raw(root, args, None, false)?;
    assert!(
        out.status.success(),
        "git {args:?} failed ({:?}):\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    Ok(String::from_utf8(out.stdout)?)
}

fn git_ok_no_lazy(root: &Path, args: &[&str]) -> Result<String> {
    let out = git_raw(root, args, None, true)?;
    assert!(
        out.status.success(),
        "GIT_NO_LAZY_FETCH=1 git {args:?} failed ({:?}):\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    Ok(String::from_utf8(out.stdout)?)
}

fn file_url(path: &Path) -> String {
    let mut url = String::from("file://");
    let path = path.to_string_lossy().replace('\\', "/");
    if !path.starts_with('/') {
        url.push('/');
    }
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.:".contains(&byte) {
            url.push(char::from(byte));
        } else {
            use std::fmt::Write;
            let _ = write!(url, "%{byte:02X}");
        }
    }
    url
}

fn create_origin(root: &Path, hash: &str) -> Result {
    fs::create_dir_all(root)?;
    git_ok(root, &["init", "-q", "-b", "main", "--object-format", hash])?;
    git_ok(root, &["config", "uploadpack.allowFilter", "true"])?;
    git_ok(root, &["config", "uploadpack.allowAnySHA1InWant", "true"])?;

    fs::create_dir_all(root.join("dir/sub"))?;
    fs::write(root.join("root.txt"), "root v1\n")?;
    fs::write(root.join("dir/mid.txt"), "mid v1\n")?;
    fs::write(root.join("dir/sub/deep.txt"), "deep v1\n")?;
    git_ok(root, &["add", "."])?;
    git_ok(root, &["commit", "-q", "-m", "c1"])?;

    fs::write(root.join("root.txt"), "root v2\n")?;
    fs::write(root.join("dir/sub/deep.txt"), "deep v2\n")?;
    git_ok(root, &["add", "."])?;
    git_ok(root, &["commit", "-q", "-m", "c2"])?;
    Ok(())
}

/// Materialize an object from `origin` as a loose object in `client` without
/// touching packs (simulating rgit's lazy promisor fetch materialization).
fn materialize_loose_from_origin(origin: &Path, client: &Path, kind: &str, oid: &str) -> Result {
    let raw = git_raw(origin, &["cat-file", kind, oid], None, false)?;
    assert!(raw.status.success(), "cat-file {kind} {oid} failed");
    let written = git_raw(
        client,
        &["hash-object", "-t", kind, "-w", "--stdin"],
        Some(&raw.stdout),
        true,
    )?;
    assert!(
        written.status.success(),
        "hash-object failed: {}",
        String::from_utf8_lossy(&written.stderr)
    );
    assert_eq!(String::from_utf8(written.stdout)?.trim(), oid);
    Ok(())
}

fn pack_summary(repo: &Path) -> Result<(usize, usize)> {
    let mut promisor = 0usize;
    let mut non_promisor = 0usize;
    let pack_dir = repo.join(".git/objects/pack");
    if !pack_dir.is_dir() {
        return Ok((0, 0));
    }
    for entry in fs::read_dir(&pack_dir)? {
        let path = entry?.path();
        if path.extension().and_then(std::ffi::OsStr::to_str) == Some("idx") {
            assert!(
                path.with_extension("pack").is_file(),
                "index without pack: {}",
                path.display()
            );
            if path.with_extension("promisor").is_file() {
                promisor += 1;
            } else {
                non_promisor += 1;
            }
        }
    }
    Ok((promisor, non_promisor))
}

fn loose_count(repo: &Path) -> Result<usize> {
    let out = git_ok_no_lazy(repo, &["count-objects", "-v"])?;
    let line = out
        .lines()
        .find_map(|line| line.strip_prefix("count:"))
        .ok_or("missing count:")?;
    Ok(line.trim().parse()?)
}

#[test]
fn fsck_tree0_lazy_loose_trees_and_negative_local_missing_dual_hash() -> Result {
    for hash in HASHES {
        let temp = tempfile::tempdir()?;
        let origin = temp.path().join("origin");
        let client = temp.path().join("client");
        create_origin(&origin, hash)?;

        git_ok(
            temp.path(),
            &[
                "clone",
                "-q",
                "--no-checkout",
                "--filter=tree:0",
                &file_url(&origin),
                "client",
            ],
        )?;

        // Lazily materialize nested loose trees (root -> dir -> dir/sub) without blobs.
        for rev in ["HEAD^{tree}", "HEAD:dir", "HEAD:dir/sub"] {
            let oid = git_ok(&origin, &["rev-parse", rev])?.trim().to_owned();
            materialize_loose_from_origin(&origin, &client, "tree", &oid)?;
        }

        // Both rgit fsck (full, no-full, connectivity-only) and git fsck --full must pass.
        let repo = Repository::discover(&client)?;
        for opts in [
            FsckOptions {
                full: true,
                strict: true,
                ..Default::default()
            },
            FsckOptions {
                full: false,
                ..Default::default()
            },
            FsckOptions {
                connectivity_only: true,
                ..Default::default()
            },
        ] {
            let report = repo.fsck(opts)?;
            assert_eq!(
                report.status, 0,
                "{hash} {opts:?}: broken={:?} missing={:?} errors={:?}",
                report.broken, report.missing, report.errors
            );
            assert!(report.broken.is_empty(), "{hash} {opts:?}");
            assert!(report.missing.is_empty(), "{hash} {opts:?}");
        }
        git_ok_no_lazy(&client, &["fsck", "--full"])?;

        // Negative control: a local commit referencing an unrelated missing blob
        // NOT promised by any `.promisor` pack MUST still fail `rgit fsck --full`.
        let bogus = "1".repeat(if hash == "sha256" { 64 } else { 40 });
        let local_blob = String::from_utf8(
            git_raw(
                &client,
                &["hash-object", "-w", "--stdin"],
                Some(b"ok\n"),
                true,
            )?
            .stdout,
        )?
        .trim()
        .to_owned();
        let bad_tree_spec =
            format!("100644 blob {local_blob}\tok.txt\n100644 blob {bogus}\tbad.txt\n");
        let bad_tree = String::from_utf8(
            git_raw(
                &client,
                &["mktree", "--missing"],
                Some(bad_tree_spec.as_bytes()),
                true,
            )?
            .stdout,
        )?
        .trim()
        .to_owned();
        let bad_commit = String::from_utf8(
            git_raw(
                &client,
                &["commit-tree", &bad_tree, "-p", "HEAD"],
                Some(b"broken local\n"),
                true,
            )?
            .stdout,
        )?
        .trim()
        .to_owned();
        git_ok_no_lazy(&client, &["update-ref", "refs/heads/broken", &bad_commit])?;

        let report = repo.fsck(FsckOptions {
            full: true,
            ..Default::default()
        })?;
        assert_ne!(
            report.status & 2,
            0,
            "{hash}: expected connectivity failure for missing non-promised blob"
        );
        assert!(
            report.missing.iter().any(|(_, id)| id.to_string() == bogus),
            "{hash}: missing report did not include bogus blob {bogus}: {:?}",
            report.missing
        );
        assert!(
            report
                .broken
                .iter()
                .any(|link| link.to.1.to_string() == bogus),
            "{hash}: broken link did not include bogus blob {bogus}: {:?}",
            report.broken
        );

        let git_fsck = git_raw(&client, &["fsck", "--full"], None, true)?;
        assert_eq!(
            git_fsck.status.code(),
            Some(2),
            "{hash}: git fsck expected rc=2"
        );
    }
    Ok(())
}

#[test]
fn fsck_local_commit_reusing_promised_blob_and_prune_exclude_promisor() -> Result {
    for hash in HASHES {
        let temp = tempfile::tempdir()?;
        let origin = temp.path().join("origin");
        let client = temp.path().join("client");
        create_origin(&origin, hash)?;

        // Part 1: blob:none clone + local commit whose local tree references an
        // absent promised blob (visited from HEAD BEFORE the promisor commit).
        git_ok(
            temp.path(),
            &[
                "clone",
                "-q",
                "--no-checkout",
                "--filter=blob:none",
                &file_url(&origin),
                "client",
            ],
        )?;
        let promised_blob = git_ok(&origin, &["rev-parse", "HEAD:dir/sub/deep.txt"])?
            .trim()
            .to_owned();
        let local_blob = String::from_utf8(
            git_raw(
                &client,
                &["hash-object", "-w", "--stdin"],
                Some(b"local\n"),
                true,
            )?
            .stdout,
        )?
        .trim()
        .to_owned();
        let tree_spec = format!(
            "100644 blob {local_blob}\tlocal.txt\n100644 blob {promised_blob}\tborrowed.txt\n"
        );
        let local_tree = String::from_utf8(
            git_raw(
                &client,
                &["mktree", "--missing"],
                Some(tree_spec.as_bytes()),
                true,
            )?
            .stdout,
        )?
        .trim()
        .to_owned();
        let local_commit = String::from_utf8(
            git_raw(
                &client,
                &["commit-tree", &local_tree, "-p", "HEAD"],
                Some(b"local reusing promised blob\n"),
                true,
            )?
            .stdout,
        )?
        .trim()
        .to_owned();
        git_ok_no_lazy(&client, &["update-ref", "refs/heads/main", &local_commit])?;

        let repo = Repository::discover(&client)?;
        let report = repo.fsck(FsckOptions {
            full: true,
            strict: true,
            ..Default::default()
        })?;
        assert_eq!(
            report.status, 0,
            "{hash}: broken={:?} missing={:?}",
            report.broken, report.missing
        );
        git_ok_no_lazy(&client, &["fsck", "--full"])?;

        // Part 2: tree:0 clone + lazy loose trees + dangling local blob ->
        // `prune --exclude-promisor-objects` must not fail on promised blobs
        // and must only list the genuinely unreachable local blob.
        let tree0 = temp.path().join("tree0");
        git_ok(
            temp.path(),
            &[
                "clone",
                "-q",
                "--no-checkout",
                "--filter=tree:0",
                &file_url(&origin),
                "tree0",
            ],
        )?;
        for rev in ["HEAD^{tree}", "HEAD:dir", "HEAD:dir/sub"] {
            let oid = git_ok(&origin, &["rev-parse", rev])?.trim().to_owned();
            materialize_loose_from_origin(&origin, &tree0, "tree", &oid)?;
        }
        let dangling = String::from_utf8(
            git_raw(
                &tree0,
                &["hash-object", "-w", "--stdin"],
                Some(b"orphan\n"),
                true,
            )?
            .stdout,
        )?
        .trim()
        .to_owned();

        let tree0_repo = Repository::discover(&tree0)?;
        let pruned = tree0_repo.prune(PruneOptions {
            dry_run: true,
            expire: Some("now"),
            exclude_promisor_objects: true,
        })?;
        assert_eq!(pruned.objects.len(), 1, "{hash}: {:?}", pruned.objects);
        assert_eq!(pruned.objects[0].0.to_string(), dangling, "{hash}");
    }
    Ok(())
}

#[test]
fn repack_and_gc_preserve_promisor_separation_dual_hash() -> Result {
    for hash in HASHES {
        for filter in ["blob:none", "tree:0"] {
            let temp = tempfile::tempdir()?;
            let origin = temp.path().join("origin");
            let client = temp.path().join("client");
            create_origin(&origin, hash)?;

            git_ok(
                temp.path(),
                &[
                    "clone",
                    "-q",
                    "--no-checkout",
                    &format!("--filter={filter}"),
                    &file_url(&origin),
                    "client",
                ],
            )?;

            let mut fetched = Vec::new();
            if filter == "tree:0" {
                for rev in ["HEAD^{tree}", "HEAD:dir", "HEAD:dir/sub"] {
                    let oid = git_ok(&origin, &["rev-parse", rev])?.trim().to_owned();
                    materialize_loose_from_origin(&origin, &client, "tree", &oid)?;
                    fetched.push(oid);
                }
            } else {
                let blob = git_ok(&origin, &["rev-parse", "HEAD:root.txt"])?
                    .trim()
                    .to_owned();
                materialize_loose_from_origin(&origin, &client, "blob", &blob)?;
                fetched.push(blob);
            }

            // Create a local commit + local tree + local blob (and an unreachable blob).
            let local_blob = String::from_utf8(
                git_raw(
                    &client,
                    &["hash-object", "-w", "--stdin"],
                    Some(b"local work\n"),
                    true,
                )?
                .stdout,
            )?
            .trim()
            .to_owned();
            let _dangling = String::from_utf8(
                git_raw(
                    &client,
                    &["hash-object", "-w", "--stdin"],
                    Some(b"dangling\n"),
                    true,
                )?
                .stdout,
            )?
            .trim()
            .to_owned();
            let local_tree = String::from_utf8(
                git_raw(
                    &client,
                    &["mktree"],
                    Some(format!("100644 blob {local_blob}\tlocal.txt\n").as_bytes()),
                    true,
                )?
                .stdout,
            )?
            .trim()
            .to_owned();
            let local_commit = String::from_utf8(
                git_raw(
                    &client,
                    &["commit-tree", &local_tree, "-p", "HEAD"],
                    Some(b"local commit\n"),
                    true,
                )?
                .stdout,
            )?
            .trim()
            .to_owned();
            git_ok_no_lazy(&client, &["update-ref", "refs/heads/main", &local_commit])?;

            let verify_membership = || -> Result {
                let mut seen = std::collections::BTreeMap::new();
                for entry in std::fs::read_dir(client.join(".git/objects/pack"))? {
                    let path = entry?.path();
                    if !path.extension().is_some_and(|e| e == "idx") {
                        continue;
                    }
                    let marked = path.with_extension("promisor").is_file();
                    let listing = git_ok_no_lazy(
                        &client,
                        &["verify-pack", "-v", path.to_str().ok_or("pack path")?],
                    )?;
                    for id in listing
                        .lines()
                        .filter_map(|line| line.split_ascii_whitespace().next())
                        .filter(|id| id.len() == local_commit.len())
                    {
                        assert!(
                            seen.insert(id.to_owned(), marked).is_none(),
                            "duplicate {id}"
                        );
                    }
                }
                for id in [&local_commit, &local_tree, &local_blob] {
                    assert_eq!(seen.get(id), Some(&false), "local {id}");
                }
                for id in &fetched {
                    assert_eq!(seen.get(id), Some(&true), "promised {id}");
                }
                Ok(())
            };
            let repo = Repository::discover(&client)?;

            // 1. repack -ad: splits promisor objects (including lazily fetched loose trees)
            //    into a `.promisor` pack and local objects into a non-promisor pack.
            repo.repack(RepackOptions {
                all: true,
                delete: true,
                ..Default::default()
            })?;
            assert_eq!(loose_count(&client)?, 0, "{hash}/{filter}");
            assert_eq!(
                pack_summary(&client)?,
                (1, 1),
                "{hash}/{filter}: expected 1 promisor + 1 non-promisor pack"
            );
            assert_eq!(
                repo.fsck(FsckOptions {
                    full: true,
                    strict: true,
                    ..Default::default()
                })?
                .status,
                0
            );
            verify_membership()?;
            git_ok_no_lazy(&client, &["fsck", "--full"])?;

            // 2. Idempotent second repack -ad (retention path).
            repo.repack(RepackOptions {
                all: true,
                delete: true,
                ..Default::default()
            })?;
            assert_eq!(pack_summary(&client)?, (1, 1), "{hash}/{filter}");
            assert_eq!(
                repo.fsck(FsckOptions {
                    full: true,
                    strict: true,
                    ..Default::default()
                })?
                .status,
                0
            );
            verify_membership()?;
            git_ok_no_lazy(&client, &["fsck", "--full"])?;

            // 3. repack -a -d --write-midx --write-bitmap-index.
            repo.repack(RepackOptions {
                all: true,
                delete: true,
                write_midx: true,
                write_bitmap: true,
                ..Default::default()
            })?;
            assert!(client.join(".git/objects/pack/multi-pack-index").is_file());
            git_ok_no_lazy(&client, &["multi-pack-index", "verify"])?;
            assert_eq!(
                repo.fsck(FsckOptions {
                    full: true,
                    strict: true,
                    ..Default::default()
                })?
                .status,
                0
            );
            verify_membership()?;
            git_ok_no_lazy(&client, &["fsck", "--full"])?;

            // 4. gc --no-detach (ordinary).
            repo.gc_with_options(GcOptions {
                prune: Prune::No,
                ..Default::default()
            })?;
            assert_eq!(pack_summary(&client)?, (1, 1), "{hash}/{filter}");
            assert_eq!(
                repo.fsck(FsckOptions {
                    full: true,
                    strict: true,
                    ..Default::default()
                })?
                .status,
                0
            );
            verify_membership()?;
            git_ok_no_lazy(&client, &["fsck", "--full"])?;

            // 5. gc --cruft --cruft-expiration=now (expires dangling local object while keeping promisor pack).
            repo.gc_with_options(GcOptions {
                cruft: Some(true),
                cruft_expiration: Some("now"),
                ..Default::default()
            })?;
            let (promisor_packs, _) = pack_summary(&client)?;
            assert_eq!(
                promisor_packs, 1,
                "{hash}/{filter}: promisor pack must survive cruft gc"
            );
            assert_eq!(
                repo.fsck(FsckOptions {
                    full: true,
                    strict: true,
                    ..Default::default()
                })?
                .status,
                0
            );
            verify_membership()?;
            git_ok_no_lazy(&client, &["fsck", "--full"])?;
        }
    }
    Ok(())
}

#[test]
fn repack_geometric_preserves_promisor_packs_and_consolidates_local() -> Result {
    for hash in HASHES {
        let temp = tempfile::tempdir()?;
        let origin = temp.path().join("origin");
        let client = temp.path().join("client");
        create_origin(&origin, hash)?;

        git_ok(
            temp.path(),
            &[
                "clone",
                "-q",
                "--no-checkout",
                "--filter=tree:0",
                &file_url(&origin),
                "client",
            ],
        )?;

        // Lazily materialize a loose tree, and also create two small local packs.
        let root_tree = git_ok(&origin, &["rev-parse", "HEAD^{tree}"])?
            .trim()
            .to_owned();
        materialize_loose_from_origin(&origin, &client, "tree", &root_tree)?;

        let repo = Repository::discover(&client)?;
        for i in 0..2 {
            let body = format!("local pack {i}\n");
            let blob = String::from_utf8(
                git_raw(
                    &client,
                    &["hash-object", "-w", "--stdin"],
                    Some(body.as_bytes()),
                    true,
                )?
                .stdout,
            )?
            .trim()
            .to_owned();
            let tree = String::from_utf8(
                git_raw(
                    &client,
                    &["mktree"],
                    Some(format!("100644 blob {blob}\tf{i}.txt\n").as_bytes()),
                    true,
                )?
                .stdout,
            )?
            .trim()
            .to_owned();
            let commit = String::from_utf8(
                git_raw(
                    &client,
                    &["commit-tree", &tree, "-p", "HEAD"],
                    Some(format!("local {i}\n").as_bytes()),
                    true,
                )?
                .stdout,
            )?
            .trim()
            .to_owned();
            git_ok_no_lazy(&client, &["update-ref", "refs/heads/main", &commit])?;
            // Pack just the newly created loose objects incrementally.
            repo.repack(RepackOptions {
                all: false,
                delete: true,
                ..Default::default()
            })?;
        }

        repo.repack_geometric(
            RepackOptions {
                delete: true,
                write_midx: true,
                ..Default::default()
            },
            2,
        )?;
        let (promisor_packs, local_packs) = pack_summary(&client)?;
        assert!(
            promisor_packs >= 1,
            "{hash}: promisor pack must be preserved"
        );
        assert_eq!(
            local_packs, 1,
            "{hash}: two small local packs should roll up into one"
        );
        assert_eq!(loose_count(&client)?, 0, "{hash}");
        assert_eq!(
            repo.fsck(FsckOptions {
                full: true,
                strict: true,
                ..Default::default()
            })?
            .status,
            0
        );
        git_ok_no_lazy(&client, &["fsck", "--full"])?;
    }
    Ok(())
}
