//! Independent Git fixtures for graph-backed history and fallback.
use crate::lifecycle_support::sha;
use crate::support::{Result, fixture, git, git_command, rgit, same};
use std::{fs, path::Path};

fn commit(root: &Path, label: &str, day: u8) -> Result {
    let date = format!("2026-01-{day:02}T00:00:00Z");
    let out = git_command(root)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .args(["commit", "--allow-empty", "-qm", label])
        .output()?;
    assert!(out.status.success(), "{out:?}");
    Ok(())
}

fn history(hash: &str, split: bool) -> Result<tempfile::TempDir> {
    let dir = fixture(hash)?;
    let root = dir.path();
    git(root, &["config", "gc.auto", "0"])?;
    commit(root, "left", 2)?;
    git(root, &["branch", "left"])?;
    git(root, &["checkout", "-q", "other"])?;
    commit(root, "right", 3)?;
    if split {
        git(
            root,
            &["commit-graph", "write", "--reachable", "--split=no-merge"],
        )?;
    }
    git(root, &["checkout", "-q", "main"])?;
    let out = git_command(root)
        .env("GIT_COMMITTER_DATE", "2026-01-04T00:00:00Z")
        .args(["merge", "-qm", "joined", "other"])
        .output()?;
    assert!(out.status.success(), "{out:?}");
    commit(root, "tip", 5)?;
    git(root, &["repack", "-ad"])?;
    git(root, &["multi-pack-index", "write"])?;
    if split {
        git(
            root,
            &["commit-graph", "write", "--reachable", "--split=no-merge"],
        )?;
        let chain = root.join(".git/objects/info/commit-graphs/commit-graph-chain");
        assert_eq!(fs::read_to_string(chain)?.lines().count(), 2);
    } else {
        git(root, &["commit-graph", "write", "--reachable"])?;
        assert!(root.join(".git/objects/info/commit-graph").is_file());
    }
    git(root, &["commit-graph", "verify"])?;
    Ok(dir)
}

fn parity(root: &Path) -> Result {
    for args in [
        &["HEAD"][..],
        &["--count", "HEAD"],
        &["--first-parent", "HEAD"],
        &["--merges", "HEAD"],
        &["--no-merges", "HEAD"],
        &["--topo-order", "HEAD"],
        &["--date-order", "HEAD"],
        &["--author-date-order", "HEAD"],
        &["--bisect", "HEAD", "^left"],
        &["--boundary", "left..HEAD"],
        &["--objects", "--count", "HEAD"],
        &["--skip=1", "--max-count=2", "HEAD"],
        &["--min-parents=1", "--max-parents=1", "HEAD"],
        &["left..HEAD"],
        &["left...other"],
        &["--left-right", "--count", "left...other"],
        &["--ancestry-path", "left..HEAD"],
        &["--since=2026-01-02T12:00:00Z", "HEAD"],
        &["--until=2026-01-03T12:00:00Z", "HEAD"],
        &["--grep=joined", "HEAD"],
        &["--author=Test", "HEAD"],
        &["--committer=Test", "HEAD"],
        &["HEAD", "--", "file.txt"],
    ] {
        same(root, &[&["rev-list"], args].concat())?;
    }
    Ok(())
}

#[test]
fn single_graph_history_matches_git() -> Result {
    for hash in ["sha1", "sha256"] {
        parity(history(hash, false)?.path())?;
    }
    Ok(())
}

#[test]
fn split_graph_history_matches_git() -> Result {
    for hash in ["sha1", "sha256"] {
        parity(history(hash, true)?.path())?;
    }
    Ok(())
}

#[test]
fn new_commits_cross_into_existing_graph() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = history(hash, true)?;
        commit(dir.path(), "above", 6)?;
        commit(dir.path(), "new tip", 7)?;
        parity(dir.path())?;
    }
    Ok(())
}

fn overwrite(path: &Path, bytes: &[u8]) -> Result {
    fs::rename(path, path.with_extension("old"))?;
    fs::write(path, bytes)?;
    fs::remove_file(path.with_extension("old"))?;
    Ok(())
}

#[test]
fn broken_graph_files_fall_back() -> Result {
    for hash in ["sha1", "sha256"] {
        for split in [false, true] {
            let dir = history(hash, split)?;
            let root = dir.path();
            let info = root.join(".git/objects/info");
            let path = if split {
                let chain = fs::read_to_string(info.join("commit-graphs/commit-graph-chain"))?;
                info.join(format!(
                    "commit-graphs/graph-{}.graph",
                    chain.lines().next().ok_or("base")?
                ))
            } else {
                info.join("commit-graph")
            };
            let expected = git(root, &["rev-list", "HEAD"])?.stdout;
            let mut bad = fs::read(&path)?;
            *bad.last_mut().ok_or("empty graph")? ^= 1;
            // An empty file is one more truncation, not an I/O failure.
            for bytes in [bad.as_slice(), &bad[..13], &[]] {
                overwrite(&path, bytes)?;
                let out = rgit(root, &["rev-list", "HEAD"])?;
                assert!(out.status.success(), "{out:?}");
                assert_eq!(out.stdout, expected);
                for args in [
                    &["rev-list", "--count", "HEAD"][..],
                    &["merge-base", "HEAD", "HEAD~1"],
                ] {
                    let theirs = git_command(root).args(args).output()?;
                    let ours = rgit(root, args)?;
                    assert_eq!(
                        ours.status.code(),
                        theirs.status.code(),
                        "{args:?}: {ours:?}"
                    );
                    assert_eq!(ours.stdout, theirs.stdout, "{args:?}");
                }
                // `log` reports graph damage and prints nothing.
                let out = rgit(root, &["log", "--oneline", "-n", "3"])?;
                assert_eq!(out.status.code(), Some(128), "{out:?}");
                assert!(out.stdout.is_empty() && !out.stderr.is_empty(), "{out:?}");
            }
            fs::remove_file(path)?;
            assert_eq!(rgit(root, &["rev-list", "HEAD"])?.stdout, expected);
        }
    }
    Ok(())
}

fn chunk(raw: &[u8], name: &[u8; 4]) -> Result<usize> {
    let entry = raw[8..]
        .as_chunks::<12>()
        .0
        .iter()
        .take(raw[6] as usize)
        .find(|entry| &entry[..4] == name)
        .ok_or("missing graph chunk")?;
    Ok(u64::from_be_bytes(entry[4..].try_into()?) as usize)
}

#[test]
fn verified_but_wrong_tip_parents_are_ignored() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = history(hash, false)?;
        let root = dir.path();
        let path = root.join(".git/objects/info/commit-graph");
        let original = fs::read(&path)?;
        let width = if hash == "sha1" { 20 } else { 32 };
        let ids = chunk(&original, b"OIDL")?;
        let data = chunk(&original, b"CDAT")?;
        let row = |name: &str| -> Result<usize> {
            let hex = git(root, &["rev-parse", name])?.stdout;
            let id = rgit_core::ObjectId::from_hex(hex.trim_ascii())?;
            Ok(original[ids..data]
                .chunks_exact(width)
                .position(|bytes| bytes == id.as_slice())
                .ok_or("row")?)
        };
        // Swap equal-level parents of the merge. Generations, corrected
        // dates, bounds and the recomputed checksum all remain valid.
        let at = data + row("HEAD^")? * (width + 16) + width;
        for parent in [row("other")? as u32, u32::MAX] {
            let mut bad = original.clone();
            bad[at..at + 4].copy_from_slice(&parent.to_be_bytes());
            bad[at + 4..at + 8].copy_from_slice(&(row("left")? as u32).to_be_bytes());
            let end = bad.len() - width;
            let digest = if width == 20 {
                sha::sha1(&bad[..end]).to_vec()
            } else {
                sha::sha256(&bad[..end]).to_vec()
            };
            bad[end..].copy_from_slice(&digest);
            overwrite(&path, &bad)?;
            let expected = git(
                root,
                &[
                    "-c",
                    "core.commitGraph=false",
                    "rev-list",
                    "--first-parent",
                    "HEAD^",
                ],
            )?
            .stdout;
            assert_eq!(
                rgit(root, &["rev-list", "--first-parent", "HEAD^"])?.stdout,
                expected
            );
        }
    }
    Ok(())
}

#[test]
fn shallow_and_replaced_history_ignore_graph_edges() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = history(hash, false)?;
        let root = dir.path();
        let parent = git(root, &["rev-parse", "HEAD^"])?.stdout;
        fs::write(root.join(".git/shallow"), &parent)?;
        same(root, &["rev-list", "--count", "HEAD"])?;
        fs::remove_file(root.join(".git/shallow"))?;
        git(root, &["replace", "HEAD^", "left"])?;
        same(root, &["rev-list", "HEAD"])?;
        same(root, &["rev-list", "--count", "HEAD"])?;
    }
    Ok(())
}

#[test]
fn graph_cannot_hide_a_missing_parent() -> Result {
    for hash in ["sha1", "sha256"] {
        let dir = fixture(hash)?;
        let root = dir.path();
        let id = String::from_utf8(git(root, &["rev-parse", "HEAD"])?.stdout)?;
        commit(root, "parent", 2)?;
        commit(root, "tip", 3)?;
        git(root, &["commit-graph", "write", "--reachable"])?;
        let path = root
            .join(".git/objects")
            .join(&id[..2])
            .join(&id.trim()[2..]);
        fs::remove_file(path)?;
        for args in [
            &["rev-list", "--count", "HEAD"][..],
            &["-c", "core.commitGraph=false", "rev-list", "HEAD"],
        ] {
            let out = rgit(root, args)?;
            assert_eq!(out.status.code(), Some(128), "{out:?}");
            assert!(out.stdout.is_empty());
        }
    }
    Ok(())
}

/// Extend `main` with a linear run of empty commits.
fn grow(root: &Path, from: usize, count: usize) -> Result {
    use std::{io::Write, process::Stdio};
    let mut child = git_command(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()?;
    {
        let mut pipe =
            std::io::BufWriter::new(child.stdin.take().ok_or("missing fast-import stdin")?);
        for i in from..from + count {
            let label = format!("c{i}");
            writeln!(
                pipe,
                "commit refs/heads/main\ncommitter Test <test@example.invalid> {} +0000\ndata {}\n{label}",
                1_767_300_000 + i * 60,
                label.len()
            )?;
            if i == from {
                writeln!(pipe, "from refs/heads/main^0")?;
            }
            writeln!(pipe)?;
        }
        pipe.flush()?;
    }
    assert!(child.wait()?.success());
    Ok(())
}

#[test]
fn concurrent_count_verification_gates_the_answer() -> Result {
    // A graph this large is counted while another thread verifies its
    // checksums and generations. The count must wait for that verdict.
    for hash in ["sha1", "sha256"] {
        for split in [false, true] {
            let dir = fixture(hash)?;
            let root = dir.path();
            git(root, &["config", "gc.auto", "0"])?;
            grow(root, 0, 4200)?;
            let info = root.join(".git/objects/info");
            if split {
                git(
                    root,
                    &["commit-graph", "write", "--reachable", "--split=no-merge"],
                )?;
            }
            grow(root, 4200, 300)?;
            let path = if split {
                git(
                    root,
                    &["commit-graph", "write", "--reachable", "--split=no-merge"],
                )?;
                let chain = fs::read_to_string(info.join("commit-graphs/commit-graph-chain"))?;
                assert_eq!(chain.lines().count(), 2);
                info.join(format!(
                    "commit-graphs/graph-{}.graph",
                    chain.lines().next().ok_or("base")?
                ))
            } else {
                git(root, &["commit-graph", "write", "--reachable"])?;
                info.join("commit-graph")
            };
            git(root, &["commit-graph", "verify"])?;
            let count = ["rev-list", "--count", "HEAD"];
            let expected = git(
                root,
                &[&["-c", "core.commitGraph=false"][..], &count].concat(),
            )?;
            assert_eq!(expected.stdout, b"4501\n");
            same(root, &count)?;

            let original = fs::read(&path)?;
            let width = if hash == "sha1" { 20 } else { 32 };
            let ids = chunk(&original, b"OIDL")?;
            let data = chunk(&original, b"CDAT")?;
            let row = |name: &str| -> Result<usize> {
                let hex = git(root, &["rev-parse", name])?.stdout;
                let id = rgit_core::ObjectId::from_hex(hex.trim_ascii())?;
                Ok(original[ids..data]
                    .chunks_exact(width)
                    .position(|bytes| bytes == id.as_slice())
                    .ok_or("row")?)
            };
            // Point an interior commit of the base layer at the root. An
            // unverified walk would stop 3,499 commits short.
            let at = data + row("HEAD~1000")? * (width + 16) + width;
            let mut bad = original.clone();
            bad[at..at + 4].copy_from_slice(&(row("HEAD~4500")? as u32).to_be_bytes());
            overwrite(&path, &bad)?;
            let out = rgit(root, &count)?;
            assert!(out.status.success(), "{out:?}");
            assert_eq!(out.stdout, expected.stdout, "stale checksum, split={split}");
            if !split {
                // With a matching checksum, only generation validation can
                // reject the edge.
                let end = bad.len() - width;
                let digest = if width == 20 {
                    sha::sha1(&bad[..end]).to_vec()
                } else {
                    sha::sha256(&bad[..end]).to_vec()
                };
                bad[end..].copy_from_slice(&digest);
                overwrite(&path, &bad)?;
                let out = rgit(root, &count)?;
                assert!(out.status.success(), "{out:?}");
                assert_eq!(out.stdout, expected.stdout, "generation mismatch");
            }
            overwrite(&path, &original)?;
            same(root, &count)?;

            // The fixture's root commit is still loose. A valid graph must
            // not count past its missing object.
            let id = String::from_utf8(git(root, &["rev-parse", "HEAD~4500"])?.stdout)?;
            fs::remove_file(
                root.join(".git/objects")
                    .join(&id[..2])
                    .join(&id.trim()[2..]),
            )?;
            let out = rgit(root, &count)?;
            assert_eq!(out.status.code(), Some(128), "{out:?}");
            assert!(out.stdout.is_empty());
        }
    }
    Ok(())
}
